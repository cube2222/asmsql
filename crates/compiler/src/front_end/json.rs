//! JSON in SQL: getting values out of it, such as with `n->'x'`, `n->>'$.x.y'`, `n.x` and `n['x']`, comparing them, and functions.

use super::{arrays, expression::{Scope, constant_text, exact, expression, integer, one_of_constants, string}, lists, making_json, maps, structs, types, unsupported, walk::walk};
use crate::{
    Comparison, Error, Expr, ExprKind, JsonFunction, Result, TextFunction, Type,
    json_values::{self, Contains, Filter, Form, Step, path, position, string::simple},
};
use sqlparser::ast::{self, AccessExpr, Ident, Subscript, TableFactor, Visitor};
use std::ops::ControlFlow;

/// The column of a query that an expression stands for. If a name with several parts isn't one, it may still be a field of a column.
pub fn column<'a, S: Scope<'a> + ?Sized>(expr: &ast::Expr, scope: &mut S) -> Result<Option<Expr>> {
    match scope.column(expr) {
        Err(Error::UnknownColumn(_)) if let ast::Expr::CompoundIdentifier(_) = expr => Ok(None),
        column => column,
    }
}

/// The first ones of several names, as an expression.
pub fn first_names(names: &[Ident], count: usize) -> ast::Expr {
    if count == 1 { ast::Expr::Identifier(names[0].clone()) } else { ast::Expr::CompoundIdentifier(names[..count].to_vec()) }
}

/// `n.x.y`, where the first names stand for a value in JSON: a column, one with the name of its table, or a field of a struct. The more of them, the better.
pub fn field(names: &[Ident], scope: &mut dyn Scope) -> Result<Expr> {
    for count in (1..names.len()).rev() {
        let fields = &names[count..];
        match scope.column(&first_names(names, count)) {
            Ok(Some(value)) if value.ty == Type::Json => return find(value, fields.iter().map(key).collect(), Form::Json),
            Ok(_) | Err(Error::UnknownColumn(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Err(Error::UnknownColumn(ast::Expr::CompoundIdentifier(names.to_vec()).to_string()))
}

fn key(name: &Ident) -> Step {
    Step::Key(name.value.as_str().into())
}

/// `n['x'][0].y`. The names before the first bracket are as in [`field`].
pub fn fields(expr: &ast::Expr, root: &ast::Expr, chain: &[AccessExpr], scope: &mut dyn Scope) -> Result<Expr> {
    let name = |part: &AccessExpr| if let AccessExpr::Dot(ast::Expr::Identifier(name)) = part { Some(name.clone()) } else { None };
    let first: Vec<Ident> = chain.iter().map_while(name).collect();
    // A single name isn't about a table.
    let named = |names: &[Ident]| {
        let all = [names, &first].concat();
        if let [name] = &all[..] { ast::Expr::Identifier(name.clone()) } else { ast::Expr::CompoundIdentifier(all) }
    };
    let (root, chain) = match root {
        ast::Expr::Identifier(name) => (named(std::slice::from_ref(name)), &chain[first.len()..]),
        ast::Expr::CompoundIdentifier(names) => (named(names), &chain[first.len()..]),
        root => (root.clone(), chain),
    };
    // The first ones can look into lists and structs, whose values can be JSON.
    let (mut value, mut chain) = (exact(&root, scope)?, chain);
    while let Some((part, rest)) = chain.split_first() {
        value = match (value.ty, part) {
            (Type::List(_) | Type::Array(_), AccessExpr::Subscript(part)) => lists::part(expr, arrays::as_list(value), part, scope)?,
            (Type::Struct(_), AccessExpr::Subscript(Subscript::Index { index })) => structs::at(expr, value, index)?,
            (Type::Map(_), AccessExpr::Subscript(Subscript::Index { index })) => maps::at(value, index, scope)?,
            (Type::Map(_), AccessExpr::Dot(ast::Expr::Identifier(name))) if let Some(value) = structs::field(&value, &name.value) => value?,
            (Type::Struct(of), AccessExpr::Dot(ast::Expr::Identifier(name))) => match structs::field(&value, &name.value) {
                Some(field) => field?,
                None => return structs::no_field(expr, &name.value, of),
            },
            _ => break,
        };
        chain = rest;
    }
    if chain.is_empty() {
        return Ok(value);
    }
    let step = |part: &AccessExpr| match part {
        AccessExpr::Dot(ast::Expr::Identifier(name)) => Some(key(name)),
        AccessExpr::Subscript(Subscript::Index { index }) => match constant_text(index) {
            Some(key) => Some(Step::Key(key.as_str().into())),
            _ => integer(index).map(place),
        },
        _ => None,
    };
    let Some(path) = chain.iter().map(step).collect() else { return unsupported(expr) };
    if value.ty == Type::Json { find(value, path, Form::Json) } else { unsupported(format!("`{expr}`, because `{root}` is {}, and neither a list, a struct nor JSON", value.ty)) }
}

fn place(number: i128) -> Step {
    position(number.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
}

/// The path of `value->step`, which is a key, a position, or a path that starts with `$`. What starts with `/` is a key as well, as in PostgreSQL, but see [`access`].
fn steps(expr: &ast::Expr, step: &ast::Expr) -> Result<Vec<Step>> {
    Ok(match (constant_text(step), integer(step)) {
        (Some(text), _) => steps_of(&text)?,
        (_, Some(number)) => vec![place(number)],
        _ => return unsupported(format!("`{expr}`, because only constants can say where a value in JSON is")),
    })
}

/// A path that starts with `$`, or a key.
pub fn steps_of(text: &str) -> Result<Vec<Step>> {
    if text.starts_with('$') { path(text).or_else(|reason| unsupported(format!("the path `{text}`: {reason}"))) } else { Ok(vec![Step::Key(text.into())]) }
}

/// `value->step`, or `value->>step`. If a list says where to look, the result is a list with a value for each of them. The functions of DuckDB, such as `json_extract`, also know
/// JSON Pointer, which writes a path as `/a/0/b`.
pub fn access(expr: &ast::Expr, value: &ast::Expr, step: &ast::Expr, form: Form, scope: &mut dyn Scope) -> Result<Expr> {
    let json = json_of(expr, value, scope)?;
    if let ast::Expr::Function(_) = expr && let Some(text) = constant_text(step) && let Some(keys) = text.strip_prefix('/') {
        return at_any(expr, json, keys.split('/').map(|key| key.replace("~1", "/").replace("~0", "~")).collect(), form);
    }
    let ast::Expr::Array(ast::Array { elem: paths, .. }) = step else { return find(json, steps(expr, step)?, form) };
    let find = |path: &ast::Expr| {
        let function = JsonFunction { path: steps(expr, path)?.into(), form };
        if function.has_several() { unsupported(format!("`{expr}`, because a path in a list can only lead to a single value")) } else { find(json.clone(), function.path.to_vec(), form) }
    };
    let found = paths.iter().map(find).collect::<Result<Vec<_>>>()?;
    let ty = Type::list(JsonFunction { path: [].into(), form }.ty());
    let list = if found.is_empty() { Expr::list(ty, &[]) } else { lists::make(found)? };
    Ok(Expr::case_if_needed(json.is_null(), Expr::null(ty), list))
}

/// Text is also read as JSON.
pub fn json_of(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let value = expression(value, scope)?;
    match value.ty {
        Type::Json => Ok(value),
        _ if types::is_null(&value) || value.ty == Type::Text => types::cast(value, Type::Json),
        ty => unsupported(format!("`{expr}`, because it's about {ty} and not JSON")),
    }
}

/// The value at a path in JSON, or a list of all values that it leads to.
fn find(json: Expr, path: Vec<Step>, form: Form) -> Result<Expr> {
    if path.is_empty() && form == Form::Json {
        return Ok(json);
    }
    let function = JsonFunction { path: path.into(), form };
    if !function.has_several() {
        return Ok(Expr::json(function, json));
    }
    if !matches!(form, Form::Json | Form::Text) {
        let ty = JsonFunction { path: [].into(), form }.ty();
        return lists::each_value(find(json, function.path.to_vec(), Form::Json)?, ty, &|value| Ok(in_form(value, form)));
    }
    // If there's nothing where the path starts, that isn't an empty list.
    let (is_there, ty) = (json.clone().is_present(), function.ty());
    Ok(Expr::case_if_needed(is_there, Expr::json(function, json), Expr::null(ty)))
}

/// `value #> '{a,0,b}'` as in PostgreSQL, or `json_extract_path(value, 'a', '0', 'b')`. A number is a key of an object, or a place in an array.
pub fn at_keys(expr: &ast::Expr, value: &ast::Expr, keys: &[ast::Expr], form: Form, scope: &mut dyn Scope) -> Result<Expr> {
    let keys = match keys {
        [ast::Expr::Array(ast::Array { elem, .. })] => elem.iter().map(constant_text).collect(),
        [keys] if matches!(expr, ast::Expr::BinaryOp { .. }) => constant_text(keys).and_then(|keys| texts_of_array(&keys)),
        keys => keys.iter().map(constant_text).collect::<Option<Vec<String>>>(),
    };
    let Some(keys) = keys else { return unsupported(format!("`{expr}`, because only a constant such as `'{{a,0,b}}'` can say where a value in JSON is")) };
    at_any(expr, json_of(expr, value, scope)?, keys, form)
}

/// The value at these keys, where a number can also be a place.
fn at_any(expr: &ast::Expr, json: Expr, keys: Vec<String>, form: Form) -> Result<Expr> {
    let mut paths = vec![vec![]];
    for key in keys {
        let mut steps = vec![Step::Key(key.as_str().into())];
        steps.extend(key.parse().ok().map(position));
        paths = steps.into_iter().flat_map(|step| paths.iter().map(move |path: &Vec<Step>| [&path[..], &[step.clone()]].concat())).collect();
        if paths.len() > MOST_PATHS {
            return unsupported(format!("`{expr}`, because so many numbers could all be keys as well"));
        }
    }
    // At most one of them leads anywhere.
    let found = paths.into_iter().map(|path| find(json.clone(), path, form)).collect::<Result<Vec<_>>>()?;
    Ok(found.into_iter().rev().reduce(|rest, found| Expr::case_if_needed(found.clone().is_present(), found, rest)).expect("there's at least one"))
}

/// For [`at_keys`].
const MOST_PATHS: usize = 16;

/// The values of `{a, "b c", 0}`, which is how PostgreSQL writes an array of texts.
pub fn texts_of_array(array: &str) -> Option<Vec<String>> {
    let mut rest = array.trim().strip_prefix('{')?.trim_start();
    let mut texts = vec![];
    if rest == "}" {
        return Some(texts);
    }
    loop {
        let mut text = String::new();
        let after = if let Some(quoted) = rest.strip_prefix('"') {
            let mut chars = quoted.char_indices();
            loop {
                match chars.next()? {
                    (at, '"') => break quoted[at + 1..].trim_start(),
                    (_, '\\') => text.push(chars.next()?.1),
                    (_, char) => text.push(char),
                }
            }
        } else {
            let end = rest.find([',', '}'])?;
            text = rest[..end].trim_end().into();
            if text.is_empty() || text.contains(['{', '"', '\\']) || text.eq_ignore_ascii_case("null") {
                return None;
            }
            &rest[end..]
        };
        texts.push(text);
        match after.strip_prefix(',') {
            Some(next) => rest = next.trim_start(),
            None => return (after == "}").then_some(texts),
        }
    }
}

// ---- Comparisons ----

/// The value itself in another form.
fn in_form(json: Expr, form: Form) -> Expr {
    Expr::json(JsonFunction { path: [].into(), form }, json)
}

/// Text that's compared with a value in JSON is read as JSON as well. It fails if it isn't valid.
fn read(text: Expr) -> Result<Expr> {
    let is_constant = matches!(text.kind, ExprKind::Text(_));
    types::cast(text, Type::Json).map_err(|error| match error {
        Error::NotConverted(what) if is_constant => Error::NotJson(what.trim_end_matches(" to JSON").into()),
        error => error,
    })
}

/// The number for comparing with others. It fails for values that aren't one.
pub fn as_number(value: Expr) -> Expr {
    if value.ty == Type::Json { in_form(value, Form::Cast(Type::Float64)) } else { value }
}

/// A value as a condition.
pub fn as_condition(value: Expr) -> Expr {
    if value.ty == Type::Json { in_form(value, Form::Cast(Type::Boolean)) } else { value }
}

/// Floats have all whole numbers below this one, and none of the others is rounded to one of those.
const FIRST_WIDE: u64 = 1 << 53;

/// Whether a number can't be a float without rounding. For columns, that's about all numbers of their type.
fn is_wide(number: &Expr) -> bool {
    number.ty == Type::Int64 && types::constant(number).is_none_or(|number| number.unsigned_abs() >= FIRST_WIDE)
}

/// A condition about the number that a value in JSON is. Usually, it's a float for that. If that isn't exact enough, whole numbers are
/// compared as such.
fn by_number(json: Expr, is_wide: bool, condition: &mut dyn FnMut(Expr) -> Result<Expr>) -> Result<Expr> {
    let float = condition(as_number(json.clone()))?;
    if !is_wide {
        return Ok(float);
    }
    let whole = in_form(json, Form::Whole);
    Ok(Expr::case_if_needed(whole.clone().is_present(), condition(whole)?, float))
}

/// Whether a value in JSON is the same number as a whole one. It's either an equality of two whole numbers, or never true, so it can also
/// connect two tables.
fn is_whole(json: Expr, other: Expr) -> Result<Expr> {
    let whole = in_form(json.clone(), Form::Whole);
    let are_numbers = as_number(json).is_present().and(other.clone().is_present());
    let is_other = Expr::case_if_needed(are_numbers, Expr::constant(0, Type::Boolean), Expr::null(Type::Boolean));
    Ok(Expr::case_if_needed(whole.clone().is_present(), types::compare(Comparison::Eq, whole, other)?, is_other))
}

/// Compares a value in JSON with something of another type, which is the same as casting it first. So it fails for values that can't be
/// converted. Only text is read as JSON instead, and then both are compared by how they are written.
///
/// Numbers are floats for that, whatever the type of the other side is. In DuckDB, 7.5 is the same as 8, because it's rounded first.
pub fn compare(op: Comparison, json: Expr, other: Expr) -> Result<Expr> {
    match other.ty {
        Type::Text => types::compare(op, json, read(other)?),
        Type::Int64 if op == Comparison::Eq && is_wide(&other) => is_whole(json, other),
        ty if types::is_number(ty) || ty.is_float() => by_number(json, is_wide(&other), &mut |number| types::compare(op, number, other.clone())),
        ty => types::compare(op, types::cast(json, ty)?, other),
    }
}

/// What a value in JSON is for [`compare`], as far as it matters for whether it's null.
pub fn compared_with(json: Expr, other: Type) -> Result<Expr> {
    match other {
        Type::Text | Type::Json => Ok(json),
        ty if types::is_number(ty) || ty.is_float() => Ok(as_number(json)),
        ty => types::cast(json, ty),
    }
}

/// `x IN (...)` for a value in JSON. If it's the same as one of the strings, it doesn't have to be a number.
pub fn one_of(json: Expr, list: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    let (mut texts, mut numbers, mut others, mut is_any_wide) = (vec![], vec![], vec![], false);
    for expr in list {
        if string(expr).is_some() {
            let ExprKind::Text(text) = read(expression(expr, scope)?)?.kind else { return unsupported(expr) };
            texts.push(text.bytes().into());
        } else if integer(expr).is_some_and(|number| i64::try_from(number).is_err()) {
            numbers.push(expr);
        } else {
            let value = expression(expr, scope)?;
            match types::constant(&value) {
                Some(_) if types::is_number(value.ty) || value.ty.is_float() => {
                    is_any_wide |= is_wide(&value);
                    numbers.push(expr);
                }
                _ => others.push(value),
            }
        }
    }
    let texts = (!texts.is_empty()).then(|| types::one_of_texts(json.clone(), texts));
    let numbers = if numbers.is_empty() { None } else { Some(by_number(json.clone(), is_any_wide, &mut |number| one_of_constants(number, &numbers, scope))?) };
    let mut parts = match (texts, numbers) {
        (Some(texts), Some(numbers)) => vec![Expr::case_if_needed(texts, Expr::constant(1, Type::Boolean), numbers)],
        (texts, numbers) => texts.into_iter().chain(numbers).collect(),
    };
    for other in others {
        parts.push(types::compare(Comparison::Eq, json.clone(), other)?);
    }
    Ok(parts.into_iter().reduce(Expr::or_if_needed).expect("the list isn't empty"))
}

// ---- Functions ----

/// `json_type` and others, which are about the value itself, or about the one at a path.
pub fn function(expr: &ast::Expr, form: Form, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    match arguments {
        [value] => Ok(in_form(json_of(expr, value, scope)?, form)),
        [value, path] => access(expr, value, path, form, scope),
        _ => unsupported(expr),
    }
}

/// There's no type `JSONB`. In PostgreSQL, it compares values and not how they're written, so another name for `JSON` would return something else without an error. The same goes for
/// its functions.
pub fn without_jsonb(query: &ast::Query) -> Result<()> {
    #[derive(Default)]
    struct Find(Option<String>);
    impl Find {
        fn look(&mut self, name: &ast::ObjectName) -> ControlFlow<()> {
            self.0 = Some(name.to_string().to_lowercase()).filter(|name| name.starts_with("jsonb_") || name == "to_jsonb");
            if self.0.is_some() { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    impl Visitor for Find {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            if let ast::Expr::Function(function) = expr { self.look(&function.name) } else { ControlFlow::Continue(()) }
        }

        fn pre_visit_table_factor(&mut self, table: &TableFactor) -> ControlFlow<()> {
            if let TableFactor::Table { name, args: Some(_), .. } | TableFactor::Function { name, .. } = table { self.look(name) } else { ControlFlow::Continue(()) }
        }
    }
    let mut found = Find::default();
    _ = walk(query, &mut found);
    found.0.map_or(Ok(()), |name| Err(Error::NoJsonbFunction { other: name.replace("jsonb", "json"), name }))
}

/// `json_typeof` and others that only PostgreSQL has, without `json_`.
pub fn of_postgres(expr: &ast::Expr, name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Option<Result<Expr>> {
    match (name, arguments) {
        ("typeof", [_]) => Some(function(expr, Form::PlainKind, arguments, scope)),
        ("extract_path", [value, keys @ ..]) => Some(at_keys(expr, value, keys, Form::Json, scope)),
        ("extract_path_text", [value, keys @ ..]) => Some(at_keys(expr, value, keys, Form::Text, scope)),
        ("array_length", [_]) => Some(function(expr, Form::Length, arguments, scope)),
        ("path_exists", [value, path]) => Some(exists(expr, value, path, scope)),
        ("path_match", [value, path]) => Some(matches(expr, value, path, scope)),
        ("path_query_array", [value, path]) => Some(found(expr, value, path, scope).and_then(making_json::to_json)),
        ("path_query_first", [value, path]) => Some(found(expr, value, path, scope).map(|list| lists::item(list, Expr::constant(1, Type::Int64)))),
        _ => None,
    }
}

/// All values that a path leads to, as a list. That's what `json_path_query` returns as rows.
pub fn found(expr: &ast::Expr, value: &ast::Expr, path: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let found = access(expr, value, path, Form::Json, scope)?;
    if lists::values_of(found.ty).is_some() {
        return Ok(found);
    }
    let ty = Type::list(Type::Json);
    let nothing = Expr::case_if_needed(json_of(expr, value, scope)?.is_present(), Expr::list(Type::Json, &[]), Expr::null(ty));
    Ok(Expr::case_if_needed(found.clone().is_present(), lists::make(vec![found])?, nothing))
}

/// `json_value`, which is null for arrays and objects.
pub fn simple_value(expr: &ast::Expr, value: &ast::Expr, path: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let path = steps(expr, path)?;
    let json = json_of(expr, value, scope)?;
    if (JsonFunction { path: path.clone().into(), form: Form::Text }).has_several() {
        return unsupported(format!("`{expr}`, because the path can lead to several values"));
    }
    let kind = find(json.clone(), path.clone(), Form::PlainKind)?;
    let has_others = types::one_of_texts(kind, [&b"array"[..], b"object"].map(Into::into).to_vec());
    Ok(Expr::case_if_needed(has_others, Expr::null(Type::Text), find(json, path, Form::Text)?))
}

/// Whether there's a value at a path, also if it's null.
pub fn exists(expr: &ast::Expr, value: &ast::Expr, path: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let json = json_of(expr, value, scope)?;
    if let Some(text) = constant_text(path).filter(|text| text.starts_with('$')) {
        let function = JsonFunction { path: steps_of(&text)?.into(), form: Form::Some };
        // One value that matches is enough.
        if function.path.iter().any(|step| matches!(step, Step::Filter(_))) {
            return Ok(Expr::json(function, json));
        }
    }
    let found = access(expr, value, path, Form::Json, scope)?;
    let exists = if lists::values_of(found.ty).is_some() { types::against(Comparison::Gt, lists::length(found), 0, 0)? } else { found.is_present() };
    Ok(Expr::case_if_needed(json.is_null(), Expr::null(Type::Boolean), exists))
}

/// `value @@ '$.a > 5'`: whether a condition is true for a value. Null if that's unknown.
pub fn matches(expr: &ast::Expr, value: &ast::Expr, condition: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let Some(condition) = constant_text(condition) else { return unsupported(format!("`{expr}`, because the condition isn't a constant")) };
    let json = json_of(expr, value, scope)?;
    let filter = Filter::alone(&condition).or_else(|reason| unsupported(format!("the condition `{condition}`: {reason}")))?;
    Ok(Expr::json(JsonFunction { path: [Step::Filter(filter.into())].into(), form: Form::Holds }, json))
}

/// `json_contains(value, wanted)`
pub fn contains(expr: &ast::Expr, value: &ast::Expr, wanted: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let json = json_of(expr, value, scope)?;
    match json_of(expr, wanted, scope)?.kind {
        ExprKind::Null => Ok(Expr::null(Type::Boolean)),
        ExprKind::Text(wanted) => Ok(has(json, Contains::new(wanted.bytes()))),
        _ => unsupported(format!("`{expr}`, because it can only look for a constant")),
    }
}

/// `value @> wanted`: whether the value has at least this. Unlike for `json_contains`, that's not about what's further inside.
pub fn contains_at_top(expr: &ast::Expr, value: &ast::Expr, wanted: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let json = expression(value, scope)?;
    if !matches!(json.ty, Type::Json | Type::Text) && !types::is_null(&json) {
        return unsupported(format!("`{expr}`, because it's about {} and not JSON", json.ty));
    }
    match json_of(expr, wanted, scope)?.kind {
        ExprKind::Null => Ok(Expr::null(Type::Boolean)),
        ExprKind::Text(wanted) => Ok(has(types::cast(json, Type::Json)?, Contains::at_top(wanted.bytes()))),
        _ => unsupported(format!("`{expr}`, because it can only look for a constant")),
    }
}

fn has(json: Expr, wanted: Contains) -> Expr {
    Expr::of_text(TextFunction::JsonContains(wanted.into()), json)
}

/// `value ? 'a'`, `value ?| ARRAY['a', 'b']` and `value ?& ARRAY['a', 'b']`: whether any or all of these are keys of an object, or strings in an array.
pub fn has_keys(expr: &ast::Expr, value: &ast::Expr, keys: &ast::Expr, has_all: bool, scope: &mut dyn Scope) -> Result<Expr> {
    let texts = match (expr, keys) {
        (ast::Expr::BinaryOp { op: ast::BinaryOperator::Question, .. }, key) => constant_text(key).map(|key| vec![key]),
        (_, ast::Expr::Array(ast::Array { elem, .. })) => elem.iter().map(constant_text).collect(),
        (_, keys) => constant_text(keys).and_then(|keys| texts_of_array(&keys)),
    };
    let Some(texts) = texts else { return unsupported(format!("`{expr}`, because it can only look for constants")) };
    let json = json_of(expr, value, scope)?;
    let mut all = Expr::constant(has_all as i64, Type::Boolean);
    for key in texts {
        let is_key = find(json.clone(), vec![Step::Key(key.as_str().into())], Form::Json)?.is_present();
        let is_there = is_key.or_if_needed(has(json.clone(), Contains::at_top(&simple(key.as_bytes()))));
        all = if has_all { types::and(all, is_there) } else { types::or(all, is_there) };
    }
    Ok(Expr::case_if_needed(json.is_present(), all, Expr::null(Type::Boolean)))
}

/// `value IS JSON`, or `value IS JSON OBJECT` and so on.
pub fn is_json(expr: &ast::Expr, value: &ast::Expr, kind: Option<ast::JsonPredicateType>, scope: &mut dyn Scope) -> Result<Expr> {
    use ast::JsonPredicateType::{Array, Object, Scalar, Value};
    let is_valid = is_valid(expr, value, scope)?;
    let shapes: &[&[u8]] = match kind {
        None | Some(Value) => return Ok(is_valid),
        Some(Array) => &[b"array"],
        Some(Object) => &[b"object"],
        Some(Scalar) => &[b"array", b"object"],
    };
    // A constant that isn't JSON can't be read, and doesn't have to be.
    if let ExprKind::Text(text) = &expression(value, scope)?.kind && !json_values::is_valid(text.bytes()) {
        return Ok(Expr::constant(0, Type::Boolean));
    }
    let has_shape = types::one_of_texts(in_form(json_of(expr, value, scope)?, Form::PlainKind), shapes.iter().map(|shape| (*shape).into()).collect());
    let has_shape = if kind == Some(Scalar) { has_shape.negated() } else { has_shape };
    Ok(Expr::case_if_needed(is_valid.clone(), has_shape, is_valid))
}

/// Whether a text is JSON.
pub fn is_valid(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let value = expression(value, scope)?;
    match value.ty {
        _ if types::is_null(&value) => Ok(Expr::null(Type::Boolean)),
        Type::Text | Type::Json => Ok(Expr::can_be_parsed(value.as_text(Type::Text), Type::Json)),
        _ => unsupported(expr),
    }
}
