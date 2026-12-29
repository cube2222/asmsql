//! Structs: `{'a': 1, 'b': 'x'}`, their fields, and functions.
//!
//! No plan knows them. Here, a struct is an [`ExprKind::Composite`], which has an expression for each field, and one that says whether the struct is there. Wherever a
//! query returns, groups or sorts by one, it has a column for each of these:
//!
//! ```text
//! SELECT s.a FROM (SELECT DISTINCT {'a': x + 1, 'b': y} AS s FROM t)
//! SELECT a FROM (SELECT DISTINCT true AS is_there, x + 1 AS a, y AS b FROM t)
//! ```
//!
//! So a field costs the same as a column of its own, through everything that a query can do, and those that nobody needs are never calculated or read.
//!
//! The first of the expressions is true, or null if there's no struct. Then all others are null as well. That's what they are without a match in an outer join, too.

use super::{Columns, Output, expression::{Scope, certain, constant_text, exact, integer}, intervals::check_key, lists, making_json, maps, types, unsupported};
use crate::{Comparison, Expr, ExprKind, StructFields, JsonFunction, Plan, Query, Result, SortKey, Type, UnsupportedColumn, json_values::{Form, Shape, Step}};
use sqlparser::ast::{self, FunctionArg, FunctionArgExpr, FunctionArgOperator, FunctionArguments, Ident};

/// The value of a struct that's there.
fn is_there() -> Expr {
    Expr::constant(1, Type::Boolean)
}

/// What a type has, if it's a struct.
pub fn fields_of(ty: Type) -> Option<&'static StructFields> {
    if let Type::Struct(fields) = ty { Some(fields) } else { None }
}

/// Whether it's a struct, and its fields.
fn taken_apart(value: Expr) -> (Expr, Vec<(String, Expr)>) {
    let Type::Struct(of) = value.ty else { unreachable!("it's a struct") };
    let mut columns = value.stored().into_iter();
    let is_there = columns.next().expect("that's the first one");
    let mut next = |_| columns.next().expect("there's one for each part");
    (is_there, of.fields.iter().map(|(name, ty)| (name.clone(), Expr::each_stored(*ty, &mut next))).collect())
}

/// A struct with these fields.
fn put_together(is_there: Expr, fields: Vec<(String, Expr)>) -> Expr {
    let ty = Type::with_fields(fields.iter().map(|(name, value)| (name.clone(), value.ty)).collect());
    Expr { ty, kind: ExprKind::Composite([is_there].into_iter().chain(fields.into_iter().flat_map(|(_, value)| value.stored())).collect()) }
}

/// All fields, which isn't possible if some of them can't be read.
pub fn all_fields(value: Expr) -> Result<(Expr, Vec<(String, Expr)>)> {
    check(value.ty)?;
    Ok(taken_apart(value))
}

/// Whether all of a value can be used.
pub fn check(ty: Type) -> Result<()> {
    match ty {
        Type::List(of) => check(*of),
        Type::Map((key, value)) => check(*key).and_then(|()| check(*value)),
        Type::Struct(of) => match of.unsupported.first() {
            Some((name, reason)) => unsupported(format!("a struct with the field `{name}`, {reason}")),
            None => of.fields.iter().try_for_each(|(_, ty)| check(*ty)),
        },
        _ => Ok(()),
    }
}

// ---- Making them ----

/// `{'a': 1}`, or a row if there are no names.
pub fn make(fields: Vec<(String, Expr)>) -> Result<Expr> {
    if fields.is_empty() {
        return unsupported("a struct without any fields");
    }
    let is_twice = |number: usize| fields[..number].iter().any(|(other, _)| !other.is_empty() && other.eq_ignore_ascii_case(&fields[number].0));
    match (0..fields.len()).find(|number| is_twice(*number)) {
        Some(number) => unsupported(format!("the name `{}` twice in a struct", fields[number].0)),
        None => Ok(put_together(is_there(), fields)),
    }
}

/// `{'a': 1, 'b': x}`
pub fn literal(fields: &[ast::DictionaryField], scope: &mut dyn Scope) -> Result<Expr> {
    make(fields.iter().map(|ast::DictionaryField { key, value }| Ok((key.value.clone(), exact(value, scope)?))).collect::<Result<_>>()?)
}

/// `row(1, 'x')`, or `(1, 'x')`
pub fn row(values: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    make(values.iter().map(|value| Ok((String::new(), exact(value, scope)?))).collect::<Result<_>>()?)
}

/// A row of a table or a subquery, as in `SELECT t FROM t`.
pub fn row_of_table(name: &Ident, columns: Columns) -> Result<Expr> {
    if let Some(column) = columns.unsupported.first() {
        return unsupported(format!("`{name}` as a struct, because of its column `{}`, {}", column.name, column.reason));
    }
    // The names can come twice in a subquery, where only the first one can be used.
    let mut fields: Vec<(String, Expr)> = vec![];
    for Output { expr, name } in columns.supported {
        if fields.iter().any(|(other, _)| other.eq_ignore_ascii_case(&name)) {
            return unsupported(format!("a struct with two columns that are called `{name}`"));
        }
        fields.push((name, expr));
    }
    make(fields)
}

/// The fields that a function gets as `a := 1`, after its first arguments.
fn named_arguments(expr: &ast::Expr, function: &ast::Function, others: usize, scope: &mut dyn Scope) -> Result<(Vec<Expr>, Vec<(String, Expr)>)> {
    let FunctionArguments::List(ast::FunctionArgumentList { duplicate_treatment: None, args, clauses }) = &function.args else { return unsupported(expr) };
    if !clauses.is_empty() || function.filter.is_some() || function.over.is_some() || function.null_treatment.is_some() || !function.within_group.is_empty() || args.len() <= others {
        return unsupported(expr);
    }
    let (first, named) = args.split_at(others);
    let value = |argument: &FunctionArg, scope: &mut dyn Scope| match argument {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) => exact(value, scope),
        _ => unsupported(expr),
    };
    let first = first.iter().map(|argument| value(argument, scope)).collect::<Result<_>>()?;
    let named = named.iter().map(|argument| match argument {
        // `a => 1` means the same.
        FunctionArg::ExprNamed { name: ast::Expr::Identifier(name), arg: FunctionArgExpr::Expr(value), operator: FunctionArgOperator::RightArrow } => {
            Ok((name.value.clone(), exact(value, scope)?))
        }
        FunctionArg::Unnamed(FunctionArgExpr::Expr(ast::Expr::BinaryOp { left, op: ast::BinaryOperator::Assignment, right })) if let ast::Expr::Identifier(name) = &**left => {
            Ok((name.value.clone(), exact(right, scope)?))
        }
        _ => unsupported(format!("`{expr}`, because its fields need names, as in `a := 1`")),
    });
    Ok((first, named.collect::<Result<_>>()?))
}

/// Those whose arguments can have names. `None` if it's another function.
pub fn with_names(expr: &ast::Expr, name: &str, function: &ast::Function, scope: &mut dyn Scope) -> Option<Result<Expr>> {
    let with_struct = |scope: &mut dyn Scope| {
        let (mut first, new) = named_arguments(expr, function, 1, scope)?;
        let value = argument(expr, first.remove(0))?;
        let (is_there, fields) = all_fields(value)?;
        Ok((is_there, fields, new))
    };
    Some(match name {
        "struct_pack" => named_arguments(expr, function, 0, scope).and_then(|(_, fields)| make(fields)),
        "struct_insert" => with_struct(scope).and_then(|(is_there, fields, new)| {
            let all = fields.into_iter().chain(new).collect();
            within(is_there, make(all)?)
        }),
        "struct_update" => with_struct(scope).and_then(|(is_there, mut fields, new)| {
            for (name, value) in new {
                match fields.iter_mut().find(|(other, _)| other.eq_ignore_ascii_case(&name)) {
                    Some((_, field)) => *field = value,
                    None => fields.push((name, value)),
                }
            }
            within(is_there, make(fields)?)
        }),
        _ => return None,
    })
}

/// The struct if another one is there.
fn within(other: Expr, value: Expr) -> Result<Expr> {
    let ty = value.ty;
    Ok(if types::constant(&other) == Some(1) { value } else { Expr::case_if_needed(other.is_present(), value, Expr::null(ty)) })
}

fn argument(expr: &ast::Expr, value: Expr) -> Result<Expr> {
    match value.ty {
        Type::Struct(_) => Ok(value),
        ty => unsupported(format!("`{expr}`, because it's about {ty} and not a struct")),
    }
}

/// All others. `None` if it's another function.
pub fn function(expr: &ast::Expr, name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Option<Result<Expr>> {
    Some(match (name, arguments) {
        ("row", [_, ..]) => row(arguments, scope),
        ("named_struct", [_, ..]) if arguments.len().is_multiple_of(2) => {
            let field = |pair: &[ast::Expr]| match constant_text(&pair[0]) {
                Some(name) => Ok((name, exact(&pair[1], scope)?)),
                None => unsupported(format!("`{expr}`, because the names of fields have to be constants")),
            };
            arguments.chunks(2).map(field).collect::<Result<_>>().and_then(make)
        }
        ("struct_extract" | "struct_extract_at" | "get_field", [value, field]) => exact(value, scope).and_then(|value| at(expr, argument(expr, value)?, field)),
        ("struct_keys", [value]) => exact(value, scope).and_then(|value| {
            let (is_there, fields) = taken_apart(argument(expr, value)?);
            let names = lists::make(fields.into_iter().map(|(name, _)| Expr::text(name.as_bytes())).collect())?;
            within(is_there, names)
        }),
        ("struct_values", [value]) => exact(value, scope).and_then(|value| {
            let (is_there, fields) = all_fields(argument(expr, value)?)?;
            within(is_there, make(fields.into_iter().map(|(_, value)| (String::new(), value)).collect())?)
        }),
        ("struct_concat", [_, ..]) => arguments.iter().map(|value| all_fields(argument(expr, exact(value, scope)?)?)).collect::<Result<Vec<_>>>().and_then(|all| {
            make(all.into_iter().flat_map(|(_, fields)| fields).collect())
        }),
        _ => return None,
    })
}

// ---- Fields ----

/// `s.a`. `None` if it's a struct without such a field, or something else.
pub fn field(value: &Expr, name: &str) -> Option<Result<Expr>> {
    // As in DuckDB, it's a key of a map.
    if let Some((Type::Text, _)) = maps::parts_of(value.ty) {
        return Some(maps::value_of(value.clone(), Expr::text(name.as_bytes())));
    }
    let of = fields_of(value.ty)?;
    if let Some((name, reason)) = of.unsupported.iter().find(|(other, _)| other.eq_ignore_ascii_case(name)) {
        return Some(unsupported(format!("the field `{name}`, {reason}")));
    }
    let number = of.fields.iter().position(|(other, _)| !other.is_empty() && other.eq_ignore_ascii_case(name))?;
    Some(Ok(nth(value.clone(), number)))
}

pub fn nth(value: Expr, number: usize) -> Expr {
    taken_apart(value).1.swap_remove(number).1
}

/// The same for several names after each other, as far as these are structs. Returns how many names that was.
pub fn fields_after(mut value: Expr, names: &[Ident]) -> Result<(Expr, usize)> {
    for (number, name) in names.iter().enumerate() {
        match field(&value, &name.value) {
            Some(found) => value = found?,
            None => return Ok((value, number)),
        }
    }
    Ok((value, names.len()))
}

/// `s['a']`, or `s[1]` for a row without names.
pub fn at(expr: &ast::Expr, value: Expr, place: &ast::Expr) -> Result<Expr> {
    let of = fields_of(value.ty).expect("it's a struct");
    match (constant_text(place), integer(place)) {
        (Some(name), _) => field(&value, &name).unwrap_or_else(|| no_field(expr, &name, of)),
        (_, Some(number)) if !of.have_names() => match usize::try_from(number).ok().filter(|number| (1..=of.fields.len()).contains(number)) {
            Some(number) => Ok(nth(value, number - 1)),
            None => unsupported(format!("`{expr}`, because the row has {} values", of.fields.len())),
        },
        (_, Some(_)) => unsupported(format!("`{expr}`, because the fields of a struct have names")),
        _ => unsupported(format!("`{expr}`, because only a constant can say which field of a struct it is")),
    }
}

pub fn no_field<T>(expr: &ast::Expr, name: &str, of: &StructFields) -> Result<T> {
    let names: Vec<String> = of.fields.iter().map(|(name, _)| format!("`{name}`")).collect();
    let others = if of.have_names() { format!("Its fields are {}", names.join(", ")) } else { "Its fields have no names".into() };
    unsupported(format!("`{expr}`, because the struct has no field `{name}`. {others}"))
}

/// All fields as columns, as in `s.*`.
pub fn as_columns(value: Expr) -> Columns {
    let of = fields_of(value.ty).expect("it's a struct");
    let supported = taken_apart(value).1.into_iter().enumerate().map(|(number, (name, expr))| {
        // As in DuckDB.
        let name = if name.is_empty() { format!("element{}", number + 1) } else { name };
        Output { expr, name }
    });
    let unsupported = of.unsupported.iter().map(|(name, reason)| UnsupportedColumn { name: name.clone(), reason: reason.clone() }).collect();
    Columns { supported: supported.collect(), unsupported, ..Columns::default() }
}

/// The same for the structs in it as well, up to this many levels.
pub fn all_columns(value: Expr, levels: usize) -> Columns {
    let mut all = Columns::default();
    let Columns { supported, unsupported, .. } = as_columns(value);
    all.unsupported = unsupported;
    for column in supported {
        if levels > 1 && fields_of(column.expr.ty).is_some() {
            let Columns { supported, unsupported, .. } = all_columns(column.expr, levels - 1);
            all.supported.extend(supported);
            all.unsupported.extend(unsupported);
        } else {
            all.supported.push(column);
        }
    }
    all
}

// ---- Several structs ----

/// Gives structs the same fields, where a name can be missing in some of them. `alike` does the same for the values of a field. All others have to be null, or missing.
pub fn alike(values: Vec<Option<Expr>>, alike: &dyn Fn(Vec<Option<Expr>>) -> Result<Vec<Expr>>) -> Result<Vec<Expr>> {
    let known: Vec<&StructFields> = values.iter().flatten().filter_map(|value| fields_of(value.ty)).collect();
    if let Some(other) = values.iter().flatten().find(|value| fields_of(value.ty).is_none() && !types::is_null(value)) {
        return unsupported(format!("choosing between a struct and {}", other.ty));
    }
    known.iter().try_for_each(|of| check(Type::of_fields((*of).clone())))?;
    // The names come from the first ones that have some.
    let have_names = known.iter().any(|of| of.have_names());
    let is_by_place = known.iter().any(|of| !of.have_names());
    let mut names: Vec<String> = vec![];
    if is_by_place {
        let first = known.iter().find(|of| of.have_names() == have_names).expect("there's one");
        if let Some(other) = known.iter().find(|of| of.fields.len() != first.fields.len()) {
            return unsupported(format!("choosing between rows with {} and {} values", first.fields.len(), other.fields.len()));
        }
        names = first.fields.iter().map(|(name, _)| name.clone()).collect();
    } else {
        for (name, _) in known.iter().flat_map(|of| &of.fields) {
            if !names.iter().any(|other| other.eq_ignore_ascii_case(name)) {
                names.push(name.clone());
            }
        }
    }
    let parts: Vec<Option<(Expr, Vec<(String, Expr)>)>> = values.into_iter().map(|value| value.filter(|value| value.is_composite()).map(taken_apart)).collect();
    let mut columns: Vec<std::vec::IntoIter<Expr>> = vec![];
    for (number, name) in names.iter().enumerate() {
        let find = |(_, fields): &(Expr, Vec<(String, Expr)>)| {
            let found = if is_by_place { fields.get(number) } else { fields.iter().find(|(other, _)| other.eq_ignore_ascii_case(name)) };
            found.map(|(_, value)| value.clone())
        };
        columns.push(alike(parts.iter().map(|part| part.as_ref().and_then(find)).collect())?.into_iter());
    }
    let mut of_next = |part: Option<(Expr, Vec<(String, Expr)>)>| {
        let fields = names.iter().cloned().zip(columns.iter_mut().map(|values| values.next().expect("there's one for each"))).collect();
        put_together(part.map_or(Expr::null(Type::Boolean), |(is_there, _)| is_there), fields)
    };
    Ok(parts.into_iter().map(&mut of_next).collect())
}

/// The type that two structs fit in, by the names of their fields, or by their places if one of them has none.
pub fn common(left: &StructFields, right: &StructFields) -> Result<Type> {
    if !left.have_names() || !right.have_names() {
        if left.fields.len() != right.fields.len() {
            return unsupported(format!("choosing between rows with {} and {} values", left.fields.len(), right.fields.len()));
        }
        let names = if left.have_names() { left } else { right };
        let field = |((left, right), named): ((&(String, Type), &(String, Type)), &(String, Type))| Ok((named.0.clone(), types::common(left.1, right.1)?));
        return left.fields.iter().zip(&right.fields).zip(&names.fields).map(field).collect::<Result<_>>().map(Type::with_fields);
    }
    let mut fields = left.fields.clone();
    for (name, ty) in &right.fields {
        match fields.iter_mut().find(|(other, _)| other.eq_ignore_ascii_case(name)) {
            Some((_, known)) => *known = types::common(*known, *ty)?,
            None => fields.push((name.clone(), *ty)),
        }
    }
    Ok(Type::with_fields(fields))
}

/// The same struct with other types, by the names of the fields. Those that it doesn't have are null.
pub fn cast(value: Expr, to: &StructFields, or_null: bool) -> Result<Expr> {
    let from = value.ty;
    let (is_there, fields) = all_fields(value)?;
    let of = fields_of(from).expect("it's a struct");
    let cast = |value: Expr, ty: Type| if or_null { types::try_cast(value, ty) } else { types::cast(value, ty) };
    let to_type = || Type::of_fields(to.clone());
    if !of.have_names() || !to.have_names() {
        if fields.len() != to.fields.len() {
            return unsupported(format!("casting {from} to {}, which has another number of fields", to_type()));
        }
        let fields = fields.into_iter().zip(&to.fields).map(|((_, value), (name, ty))| Ok((name.clone(), cast(value, *ty)?))).collect::<Result<_>>()?;
        return Ok(put_together(is_there, fields));
    }
    let is_same = |name: &str, other: &str| name.eq_ignore_ascii_case(other);
    if !to.fields.iter().any(|(name, _)| fields.iter().any(|(other, _)| is_same(name, other))) {
        return unsupported(format!("casting {from} to {}, because they have no field in common", to_type()));
    }
    let field = |(name, ty): &(String, Type)| {
        let found = fields.iter().find(|(other, _)| is_same(name, other)).map(|(_, value)| value.clone());
        Ok((name.clone(), found.map_or(Ok(Expr::null(*ty)), |value| cast(value, *ty))?))
    };
    let fields = to.fields.iter().map(field).collect::<Result<_>>()?;
    Ok(put_together(is_there, fields))
}

/// The fields of an object in JSON. Everything else that isn't null is an error, or null if `or_null`. Fields that aren't there are null.
pub fn of_json(value: Expr, to: &StructFields, or_null: bool) -> Result<Expr> {
    if !to.have_names() {
        return unsupported(format!("casting JSON to {}, because its fields have no names", Type::of_fields(to.clone())));
    }
    let has_shape = JsonFunction { path: [].into(), form: Form::Is(Shape::Object) };
    let has_shape = if or_null { Expr::json_or_null(has_shape, value.clone()) } else { Expr::json(has_shape, value.clone()) };
    let is_there = Expr::case_if_needed(has_shape, is_there(), Expr::null(Type::Boolean));
    let field = |(name, ty): &(String, Type)| {
        // As text, it has no quotes.
        let form = if *ty == Type::Text { Form::Text } else { Form::Json };
        let found = Expr::json(JsonFunction { path: [Step::Key(name.as_str().into())].into(), form }, value.clone());
        Ok((name.clone(), if or_null { types::try_cast(found, *ty)? } else { types::cast(found, *ty)? }))
    };
    let fields = to.fields.iter().map(field).collect::<Result<_>>()?;
    Ok(put_together(is_there, fields))
}

// ---- Comparing ----

/// As in DuckDB, nulls in the same field are equal, and come after everything else. Only without one of the values, the result is null. These can also be lists of structs.
pub fn compare(op: Comparison, left: Expr, right: Expr) -> Result<Expr> {
    let mut both = types::alternatives(vec![Some(left), Some(right)])?.into_iter();
    let (left, right) = (both.next().expect("there are two"), both.next().expect("there are two"));
    let is_missing = [&left, &right].into_iter().map(|side| side.clone().stored().swap_remove(0)).filter(|first| types::constant(first) != Some(1)).map(Expr::is_null).reduce(types::or);
    let columns = |by: &dyn Fn(Expr) -> Result<Vec<Expr>>| -> Result<Vec<(Expr, Expr)>> { Ok(by(left.clone())?.into_iter().zip(by(right.clone())?).collect()) };
    let same = || columns(&|side| Ok(side.stored()));
    let holds = match op {
        Comparison::Eq => certain(are_same(same()?)?),
        Comparison::Ne => certain(are_same(same()?)?).negated(),
        Comparison::Lt | Comparison::Le => is_before(columns(&order_columns)?, op == Comparison::Le)?,
        Comparison::Gt | Comparison::Ge => is_before(columns(&order_columns)?.into_iter().map(|(left, right)| (right, left)).collect(), op == Comparison::Ge)?,
    };
    Ok(is_missing.map_or(holds.clone(), |is_missing| Expr::case_if_needed(is_missing, Expr::null(Type::Boolean), holds)))
}

/// Null if only one of them is.
fn is_same(left: Expr, right: Expr) -> Result<Expr> {
    // Such as whether structs within others are there.
    if left == right && types::constant(&left).is_some() {
        return Ok(is_there());
    }
    check_key(left.ty)?;
    Ok(types::same_or_null(left, right))
}

fn are_same(columns: Vec<(Expr, Expr)>) -> Result<Expr> {
    let all = columns.into_iter().map(|(left, right)| is_same(left, right)).collect::<Result<Vec<Expr>>>()?;
    let is_open = |same: &Expr| types::constant(same) != Some(1);
    Ok(all.into_iter().filter(is_open).reduce(types::and).unwrap_or(is_there()))
}

/// Whether the first column that isn't the same comes before the other one.
fn is_before(columns: Vec<(Expr, Expr)>, or_same: bool) -> Result<Expr> {
    columns.into_iter().rev().try_fold(Expr::constant(or_same as i64, Type::Boolean), |rest, (left, right)| {
        let is_same = is_same(left.clone(), right.clone())?;
        if types::constant(&is_same) == Some(1) {
            return Ok(rest);
        }
        let less = types::compare(Comparison::Lt, left.clone(), right.clone())?;
        let less = Expr::case_if_needed(left.is_null(), Expr::constant(0, Type::Boolean), Expr::case_if_needed(right.is_null(), is_there(), less));
        Ok(Expr::case_if_needed(is_same, rest, less))
    })
}

/// The larger or the smaller one of two that have the same type. If one of them is null, it's the other one.
pub fn extreme(largest: bool, left: Expr, right: Expr) -> Result<Expr> {
    let is_left = compare(if largest { Comparison::Ge } else { Comparison::Le }, left.clone(), right.clone())?;
    // Without one of them, that's null.
    let is_left = is_left.or(right.clone().is_null());
    Ok(Expr::case_if_needed(is_left, left, right))
}

/// The columns that decide about the order of a struct, one after the other. For a list of structs, those of all values would have to take turns, so it's a [text](lists::order_key).
pub fn order_columns(value: Expr) -> Result<Vec<Expr>> {
    let value = value.without_small();
    match value.ty {
        Type::Struct(_) => {
            let (is_there, fields) = all_fields(value)?;
            let fields = fields.into_iter().map(|(_, field)| order_columns(field)).collect::<Result<Vec<_>>>()?;
            Ok([is_there].into_iter().chain(fields.concat()).collect())
        }
        // The same goes for a map.
        ty if value.is_composite() => {
            check(ty)?;
            let is_missing = value.clone().is_null();
            Ok(vec![Expr::case_if_needed(is_missing, Expr::null(Type::Text), lists::order_key(value)?)])
        }
        ty => check_key(ty).map(|()| vec![value]),
    }
}

/// The keys that a value is sorted by.
pub fn sort_keys(value: Expr, descending: bool, nulls_first: bool) -> Result<Vec<SortKey>> {
    let is_struct = fields_of(value.ty).is_some();
    let columns = order_columns(value)?.into_iter().enumerate();
    // Whether a struct is there may be clear already.
    let columns = columns.filter(|(number, column)| !(is_struct && *number == 0 && types::constant(column).is_some()));
    // Within a struct, null is the largest value.
    let key = |(number, column): (usize, Expr)| SortKey { expr: lists::in_order(column), descending, nulls_first: if number == 0 { nulls_first } else { descending } };
    Ok(columns.map(key).collect())
}

// ---- As a single value ----

/// All of a struct as one text, which is different for different ones: a list of its columns, where each of them is in a list of its own. That's only for what can't be done
/// with several columns, such as finding the value that comes most often.
pub fn packed(value: Expr) -> Result<Expr> {
    check(value.ty)?;
    let is_missing = value.clone().is_null();
    let columns = value.stored().into_iter().map(|column| {
        check_key(column.ty)?;
        Ok(lists::make(vec![column])?.as_text(Type::Text))
    });
    let packed = lists::make(columns.collect::<Result<_>>()?)?;
    let ty = packed.ty;
    Ok(Expr::case_if_needed(is_missing, Expr::null(ty), packed).as_text(Type::Text))
}

/// The struct again.
pub fn unpacked(packed: Expr, ty: Type) -> Expr {
    let one = |place: i64| Expr::constant(place, Type::Int64);
    let columns = packed.as_text(Type::list(Type::Text));
    let mut place = 0;
    Expr::each_stored(ty, &mut |ty| {
        place += 1;
        lists::item(lists::item(columns.clone(), one(place)).as_text(Type::list(ty)), one(1))
    })
}

/// How a function that returns one of several values gets it, such as `lag`. A struct has more than one column.
#[derive(Clone, Copy)]
pub enum Parts {
    Itself,
    /// There's a function for each column of this type.
    Columns(Type),
    /// It's about [`packed`] values, for functions that would choose something else for each column.
    Packed(Type),
}

impl Parts {
    /// What the functions are about, given the value.
    pub fn of(value: Expr, is_packed: bool) -> Result<(Vec<Expr>, Parts)> {
        let ty = value.ty;
        let value = value.without_small();
        Ok(match value.is_composite() {
            false => (vec![value], if ty.is_composite() { Parts::Columns(ty) } else { Parts::Itself }),
            true if is_packed => (vec![packed(value)?], Parts::Packed(ty)),
            true => {
                check(ty)?;
                (value.stored(), Parts::Columns(ty))
            }
        })
    }

    /// The value, given the columns with the results.
    pub fn value(self, columns: &mut dyn Iterator<Item = Expr>) -> Expr {
        let mut next = || columns.next().expect("there's one for each part");
        match self {
            Parts::Itself => next(),
            Parts::Columns(ty) => Expr::each_stored(ty, &mut |_| next()),
            Parts::Packed(ty) => unpacked(next(), ty),
        }
    }
}

/// A value within a struct or a map. As in DuckDB, JSON gets quotes there, unlike in a list.
pub fn part_as_text(value: Expr) -> Result<Expr> {
    let is_missing = value.clone().is_null();
    let value = if value.ty == Type::Json { value.as_text(Type::Text) } else { value };
    Ok(Expr::case_if_needed(is_missing, Expr::text(b"NULL"), lists::as_part(value)?))
}

/// As it's printed in DuckDB: `{'a': 1, 'b': 'x, y', 'c': NULL}`, or `(1, x)` for a row.
pub fn as_text(value: Expr) -> Result<Expr> {
    let have_names = fields_of(value.ty).expect("it's a struct").have_names();
    let (is_there, fields) = all_fields(value)?;
    let end: &[u8] = match fields.len() {
        _ if have_names => b"}",
        1 => b",)",
        _ => b")",
    };
    let mut parts = vec![];
    for (number, (name, value)) in fields.into_iter().enumerate() {
        let start = match (have_names, number) {
            (true, 0) => "{".into(),
            (false, 0) => "(".into(),
            _ => ", ".to_string(),
        };
        parts.push(Expr::text((if have_names { format!("{start}{}: ", lists::quoted(&name)) } else { start }).as_bytes()));
        parts.push(part_as_text(value)?);
    }
    parts.push(Expr::text(end));
    let text = types::concat(parts)?;
    Ok(if types::constant(&is_there) == Some(1) { text } else { Expr::case_if_needed(is_there.is_present(), text, Expr::null(Type::Text)) })
}

/// An object, or an array for a row.
pub fn to_json(value: Expr) -> Result<Expr> {
    let have_names = fields_of(value.ty).expect("it's a struct").have_names();
    let (is_there, fields) = all_fields(value)?;
    let json = if have_names {
        making_json::of_fields(fields.into_iter().map(|(name, value)| (Expr::text(name.as_bytes()), value)).collect())?
    } else {
        making_json::of_values(fields.into_iter().map(|(_, value)| value).collect())?
    };
    Ok(if types::constant(&is_there) == Some(1) { json } else { Expr::case_if_needed(is_there.is_present(), json, Expr::null(Type::Json)) })
}

// ---- Queries ----

/// Everything that's possible with a struct has taken it apart by now.
pub fn check_plan(plan: &Plan) -> Result<()> {
    let of_tables = plan.tables().into_iter().flat_map(|(origin, _)| origin.exprs());
    match plan.exprs().into_iter().chain(of_tables).find_map(|expr| expr.find(|expr| expr.ty.is_composite()).first().map(|found| found.ty)) {
        Some(ty) => unsupported(format!("something in this query with {ty}")),
        None => Ok(()),
    }
}

impl Query {
    /// Returns these for each row of its input.
    pub(super) fn returning(input: Plan, outputs: Vec<Output>) -> Query {
        let mut query = Query::new(Plan::Project { input: Box::new(input), columns: vec![] }, vec![]);
        query.set_outputs(outputs);
        query
    }

    /// Returns something else for each row.
    pub(super) fn set_outputs(&mut self, outputs: Vec<Output>) {
        let composite = outputs.iter().enumerate().filter(|(_, output)| output.expr.is_composite()).map(|(number, output)| (number, output.expr.ty)).collect();
        let names = outputs.iter().flat_map(|output| output.expr.ty.stored_names(&output.name)).collect();
        self.set_columns(outputs.into_iter().flat_map(|output| output.expr.stored()).collect(), names);
        self.composite = composite;
    }

    /// What it returns, where a struct is a single value.
    pub(super) fn all_outputs(&self) -> Vec<Output> {
        let mut columns = self.names.iter().zip(self.all_columns());
        let mut outputs = vec![];
        while let Some((name, first)) = columns.next() {
            let mut first = Some(first);
            let mut next = |_| first.take().unwrap_or_else(|| columns.next().expect("there's one for each part").1);
            let expr = match self.composite.get(&outputs.len()) {
                Some(ty) => Expr::each_stored(*ty, &mut next),
                None => next(Type::Boolean),
            };
            outputs.push(Output { expr, name: name.clone() });
        }
        outputs
    }
}
