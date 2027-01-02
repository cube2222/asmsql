//! Turns expressions in SQL into typed ones.

use super::{Columns, Output, arrays, best_rows::{self, Which}, blobs, changing_json, counts, days, grouping::Keys, integers, intervals, json, lambda, level::Level, list_functions, lists, making_json, maps, math, outside::is_name, pairs, patterns, printed, quantiles::{self, Quantiles}, random, series::Series, sort_keys, star::Star, structs::{self, Parts}, subqueries::{self, Around}, summary, tables::TableScope, template::filled, tries, texts, types, unnest, unsigned, unsupported, uuids, windows, zones};
use crate::{
    Aggregate, Arithmetic, BestRow, CalculatedLike, CalculatedRegex, Case, Comparison, ConstantText, Error, Expr, ExprKind, Precision, Regex, Result, RowFunction, SortKey, Spread, TextFunction, TextOfRows, Trim, Type, Zone, json_values::{Form, Shape}, parse_text,
    text::cannot_convert,
};
use sqlparser::ast::{
    self, BinaryOperator, CastKind, CeilFloorKind, DataType, DateTimeField, ExactNumberInfo, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, InTarget, TimezoneInfo, TrimWhereField,
    UnaryOperator,
};
use std::collections::HashMap;

/// What expressions in some part of a query are made of.
pub trait Scope<'a> {
    /// What it can use apart from its own columns.
    fn around(&self) -> Around<'a>;

    /// The column of the input that has the value of this expression. `None` if it has to be calculated.
    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>>;

    /// Whether a name is about one of its own tables.
    fn has(&self, _name: &ast::Expr) -> bool {
        false
    }

    /// What `*` stands for. Columns that it replaces are still there.
    fn all(&self, _star: &Star) -> Result<Columns> {
        unsupported("`*` without a table")
    }

    /// All columns of a table that is called this, if no column is.
    fn row(&self, _name: &Ident) -> Option<Columns> {
        None
    }

    /// What a column is called where it comes from, which can have other capital letters than here.
    fn name_of(&self, _column: &ast::Expr) -> Option<String> {
        None
    }

    /// The items of the same `SELECT` whose names it can use.
    fn results(&mut self) -> Option<&mut Results<'a>> {
        None
    }

    /// Numbers that tell the rows apart, see [`random`]. None if there's only one.
    fn rows(&mut self) -> Result<Vec<Expr>> {
        Ok(vec![])
    }

    /// The same for the row of the query around it, as a single number. `None` if nothing in here depends on that.
    fn outer_row(&mut self) -> Result<Option<Expr>> {
        let row = self.around().outer.map(|outer| outer.column(&random::name_of_row()));
        if let Some(Err(Error::UnknownColumn(_))) = row { Ok(None) } else { row.transpose() }
    }
}

/// The first items of a `SELECT`. An expression can use their names: `SELECT a + 1 AS b, b * 2`. As in DuckDB, those are the items before it, and all of them for
/// the rest of the query. A column with that name comes first, also one of the query around this one, because that's what it means in standard SQL.
#[derive(Clone, Copy, Default)]
pub struct Results<'a> {
    pub items: &'a [ast::SelectItem],
    pub count: usize,
}

impl<'a> Results<'a> {
    /// What a name stands for, and the number of the item. If several ones have it, that's the last one.
    pub fn find(&self, name: &ast::Expr) -> Option<(&'a ast::Expr, usize)> {
        let ast::Expr::Identifier(name) = name else { return None };
        self.items[..self.count].iter().enumerate().rev().find_map(|(number, item)| match item {
            ast::SelectItem::ExprWithAlias { expr, alias } if alias.value.eq_ignore_ascii_case(&name.value) => Some((expr, number)),
            _ => None,
        })
    }
}

/// Does something while only the first items can be used by their names.
pub fn with_results<'a, S: Scope<'a> + ?Sized, T>(scope: &mut S, count: usize, run: impl FnOnce(&mut S) -> T) -> T {
    let before = scope.results().map(|results| std::mem::replace(&mut results.count, count));
    let result = run(scope);
    scope.results().into_iter().zip(before).for_each(|(results, before)| results.count = before);
    result
}

/// The value of an item of the same `SELECT`, given its name.
pub fn aliased<'a>(name: &ast::Expr, scope: &mut dyn Scope<'a>) -> Result<Expr> {
    let found = scope.results().and_then(|results| results.find(name));
    let Some((expr, number)) = found else { return Err(Error::UnknownColumn(name.to_string())) };
    // Each use has a copy of it, so a few items that use the one before twice would already be huge.
    with_results(scope, number, |scope| exact(expr, scope)).and_then(checked_size)
}

/// The keys and aggregates of each group, which are the columns of `Plan::Aggregate`. Collects the
/// aggregates that are needed.
pub struct GroupScope<'a> {
    pub table: TableScope<'a>,
    pub keys: Keys,
    pub aggregates: Vec<Aggregate>,
    /// Their numbers.
    pub known: HashMap<Aggregate, usize>,
    /// The groups, once all of their aggregates are known.
    pub level: Option<&'a Level>,
}

impl GroupScope<'_> {
    /// The column of an aggregate, which can be there already.
    fn aggregate(&mut self, aggregate: Aggregate) -> Expr {
        let ty = aggregate.ty();
        let number = *self.known.entry(aggregate).or_insert_with_key(|aggregate| {
            self.aggregates.push(aggregate.clone());
            self.aggregates.len() - 1
        });
        Expr::column(self.keys.types().len() + number, ty)
    }

    /// Something about the values that the outer rows have. Each group belongs to some of them, but only has what tells them apart. The others are fetched once
    /// something needs them.
    fn fetched(&self, value: &Expr) -> Option<Expr> {
        let Around { context, outer, .. } = self.table.around();
        let (values, columns) = outer?.values()?;
        let position = |number: usize| columns.iter().position(|column| column.column_number() == number);
        if value.columns().is_empty() || value.column_numbers().into_iter().any(|number| position(number).is_none()) {
            return None;
        }
        let keys = columns[..values.keys].iter().map(|key| self.keys.carried(key)).collect::<Option<Vec<Expr>>>()?;
        let fetched = self.level?.fetch(context, values, &keys);
        Some(value.map_columns(&|number| fetched[position(number).expect("it's one of these")].column_number()))
    }

    /// Of all columns that a group has.
    pub fn types(&self) -> Vec<Type> {
        self.keys.types().into_iter().chain(self.aggregates.iter().map(|aggregate| aggregate.ty())).collect()
    }
}

impl<'a> Scope<'a> for GroupScope<'a> {
    fn around(&self) -> Around<'a> {
        Around { level: self.level, ..self.table.around() }
    }

    fn has(&self, name: &ast::Expr) -> bool {
        self.table.has(name)
    }

    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>> {
        if random::is_row(expr) {
            return random::any_row(self).map(Some);
        }
        let context = self.table.around().context;
        if !context.is_about_columns()
            && self.table.results().is_some_and(|results| results.find(expr).is_some())
            && let Err(Error::UnknownColumn(_)) = context.only_columns(|| self.table.column(expr))
        {
            // It can have aggregates in it.
            return aliased(expr, self).map(Some);
        }
        if let ast::Expr::Function(function) = expr
            && is_aggregate(function)
        {
            self.table.check_place(function)?;
            let aggregates = aggregates(expr, function, &mut self.table)?;
            let has_joins = self.table.has_joins();
            let columns: Vec<Expr> = aggregates.parts.iter().cloned().map(|aggregate| self.aggregate(if has_joins { aggregate.of_join() } else { aggregate })).collect();
            return Ok(Some(aggregates.value(columns.into_iter())));
        }
        if let ast::Expr::Function(function) = expr
            && is_grouping(function)
        {
            self.table.check_place(function)?;
            let keys = &self.keys;
            return keys.grouping(expr, function, |key| Ok(keys.find(key, &context.only_columns(|| exact(key, &mut self.table))?, &self.table))).map(Some);
        }
        match expr {
            _ if is_name(expr) && let Some(column) = json::column(expr, &mut self.table)? => {
                if column.clone().stored()[0].kind == ExprKind::Unknown {
                    // It's from the query around this one, so it's the same for all rows.
                    return Ok(Some(column));
                }
                let key = self.keys.find(expr, &column, &self.table).or_else(|| self.fetched(&column));
                key.ok_or_else(|| Error::NotGrouped(expr.to_string())).map(Some)
            }
            _ => Ok(match exact(expr, &mut self.table) {
                Ok(value) => self.keys.find(expr, &value, &self.table).map(|key| {
                    // Constants stay constants, also if one is a key.
                    if types::constant(&value).is_some() && !self.keys.can_be_missing() { value } else { key }
                }),
                // No more subqueries can be joined with the rows by now. The table still knows those in keys, but not if one is a constant in the end.
                Err(_) if subqueries::is_about_subquery(expr) => self.keys.find_written(expr, &self.table),
                // It has aggregates.
                Err(_) => None,
            }),
        }
    }

    fn all(&self, star: &Star) -> Result<Columns> {
        let key = |output: Output| {
            if star.replacement(&output.name).is_some() {
                return Ok(output);
            }
            let name = ast::Expr::Identifier(Ident::new(output.name.clone()));
            let key = self.keys.find(&name, &output.expr, &self.table).ok_or(Error::NotGrouped(output.name))?;
            Ok(Output { expr: key, name: name.to_string() })
        };
        let Columns { supported, unsupported, .. } = self.table.all(star)?;
        Ok(Columns { supported: supported.into_iter().map(key).collect::<Result<_>>()?, unsupported, ..Columns::default() })
    }

    fn name_of(&self, column: &ast::Expr) -> Option<String> {
        self.table.name_of(column)
    }

    fn results(&mut self) -> Option<&mut Results<'a>> {
        self.table.results()
    }

    fn rows(&mut self) -> Result<Vec<Expr>> {
        let keys: Vec<Expr> = self.keys.types().into_iter().enumerate().map(|(number, ty)| Expr::column(number, ty)).collect();
        random::number_for(keys)
    }

    fn outer_row(&mut self) -> Result<Option<Expr>> {
        // If each group belongs to some values of outer rows, these are among the keys.
        Ok(self.table.outer_row()?.filter(|row| row.kind == ExprKind::Unknown))
    }
}

/// Names can also be those of columns in the result, which are mostly aliases.
pub struct AliasScope<'s, 'a> {
    pub input: &'s mut dyn Scope<'a>,
    pub outputs: &'s [Output],
    /// Whether an alias is meant if the input has a column with the same name. That's the case in `ORDER BY`, but only
    /// if the name is all there is. In larger expressions, it's the column, as in PostgreSQL and DuckDB.
    pub alias_first: bool,
}

impl<'a> Scope<'a> for AliasScope<'_, 'a> {
    fn around(&self) -> Around<'a> {
        self.input.around()
    }

    fn has(&self, name: &ast::Expr) -> bool {
        self.input.has(name)
    }

    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>> {
        let ast::Expr::Identifier(name) = expr else { return self.input.column(expr) };
        if self.input.results().is_some_and(|results| results.find(expr).is_some()) {
            return if self.alias_first { aliased(expr, &mut *self.input).map(Some) } else { self.input.column(expr) };
        }
        let is_named = |output: &&Output| output.name.eq_ignore_ascii_case(&name.value);
        let mut named = self.outputs.iter().filter(is_named).map(|output| &output.expr);
        let alias = named.next().cloned();
        // Such as after `SELECT a.x, b.x`.
        if named.any(|other| Some(other) != alias.as_ref())
            && let Err(error @ (Error::AmbiguousName(_) | Error::SameNames { .. })) = self.input.column(expr)
        {
            return Err(error);
        }
        match alias {
            Some(alias) if self.alias_first => Ok(Some(alias)),
            Some(alias) => match self.input.around().context.only_columns(|| self.input.column(expr)) {
                Err(Error::UnknownColumn(_)) => Ok(Some(alias)),
                column => column,
            },
            None => self.input.column(expr),
        }
    }

    fn row(&self, name: &Ident) -> Option<Columns> {
        self.input.row(name)
    }

    fn results(&mut self) -> Option<&mut Results<'a>> {
        self.input.results()
    }

    fn rows(&mut self) -> Result<Vec<Expr>> {
        self.input.rows()
    }

    fn outer_row(&mut self) -> Result<Option<Expr>> {
        self.input.outer_row()
    }
}

/// For expressions that don't depend on any rows of the query.
pub struct NoColumns<'a>(pub Around<'a>);

impl<'a> Scope<'a> for NoColumns<'a> {
    fn around(&self) -> Around<'a> {
        self.0
    }

    fn column(&mut self, expr: &ast::Expr) -> Result<Option<Expr>> {
        match (expr, self.0.outer) {
            (_, Some(outer)) if is_name(expr) => outer.column(expr).map(Some),
            (_, None) if is_name(expr) => Err(Error::UnknownColumn(expr.to_string())),
            _ => Ok(None),
        }
    }
}

/// The value of an expression. For small numbers, it has a [larger type](Expr::without_small), because it makes no difference to most of what's done with it.
pub fn expression(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    exact(expr, scope).map(Expr::without_small)
}

/// The same with the type that it has in SQL.
pub fn exact(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let value = any_expression(expr, scope)?;
    // Only these get copies of conditions. Without any, a long list of them is fine.
    let can_grow = match &value.kind {
        ExprKind::Case { .. } | ExprKind::Concat(_) => true,
        ExprKind::And(parts) | ExprKind::Or(parts) => parts.iter().any(Expr::repeats_conditions),
        _ => false,
    };
    if can_grow { checked_size(value) } else { Ok(value) }
}

fn checked_size(value: Expr) -> Result<Expr> {
    if value.is_too_large() { Err(Error::TooLarge) } else { Ok(value) }
}

fn any_expression(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    match (json::column(expr, scope), expr) {
        (Ok(Some(column)), _) => return Ok(column),
        (Ok(None), _) => {}
        // All of a row, as in `SELECT t FROM t`.
        (Err(Error::UnknownColumn(_)), ast::Expr::Identifier(name)) if let Some(columns) = scope.row(name) => return structs::row_of_table(name, columns),
        (Err(error), _) => return Err(error),
    }
    match expr {
        ast::Expr::CompoundIdentifier(names) => json::field(names, scope),
        ast::Expr::CompoundFieldAccess { root, access_chain } if let Some(group) = texts::group_of_match(root, access_chain, scope) => group,
        ast::Expr::CompoundFieldAccess { root, access_chain } => json::fields(expr, root, access_chain, scope),
        ast::Expr::Nested(inner) => exact(inner, scope),
        ast::Expr::Value(value) => literal(expr, &value.value),
        ast::Expr::TypedString(string) if let Some(ty) = day_type(&string.data_type, scope.around().context.zone) => match literal_of(&string.value.value, with_nanos(ty)) {
            // The digits say how exact it has to be, as in standard SQL.
            Ok(exact) if matches!(ty.without_zone(), Type::Timestamp) && types::constant(&exact).is_some_and(|number| number % 1000 != 0) => Ok(exact),
            _ => literal_of(&string.value.value, ty),
        },
        ast::Expr::TypedString(string) if matches!(string.data_type, DataType::Time(..)) || sql_type(&string.data_type, scope).is_ok_and(Type::is_time_of_day) => {
            // As for timestamps, digits after the microseconds make it another type.
            let (time, exact) = (literal_of(&string.value.value, sql_type(&string.data_type, scope)?)?, literal_of(&string.value.value, Type::TimeNs)?);
            Ok(if types::constant(&types::as_time(time.clone(), Type::TimeNs)) == types::constant(&exact) { time } else { exact })
        }
        // Any other type, as in `INTEGER '5'`.
        ast::Expr::TypedString(string) => {
            let text = Box::new(ast::Expr::Value(string.value.clone()));
            exact(&ast::Expr::Cast { kind: CastKind::Cast, expr: text, data_type: string.data_type.clone(), format: None }, scope)
        }
        _ if intervals::can_be_interval(expr) => intervals::calculated(expr, scope)?.value(),
        ast::Expr::UnaryOp { op, expr: inner } => match op {
            UnaryOperator::Plus => exact(inner, scope),
            UnaryOperator::BitwiseNot => integers::flipped(exact(inner, scope)?),
            UnaryOperator::Not => Ok(not(predicate(inner, scope)?)),
            _ => unsupported(expr),
        },
        ast::Expr::BinaryOp { left, op, right } => binary(expr, left, op, right, scope),
        ast::Expr::Between { expr: value, negated, low, high } => {
            let within = types::and(comparison(value, Comparison::Ge, low, scope)?, comparison(value, Comparison::Le, high, scope)?);
            Ok(if *negated { not(within) } else { within })
        }
        ast::Expr::In { expr: value, target: InTarget::List(list), negated, global: false } => {
            let within = one_of(value, list, scope)?;
            Ok(if *negated { not(within) } else { within })
        }
        ast::Expr::Like { .. } | ast::Expr::ILike { .. } if let Some(any) = patterns::any_like(expr, scope) => any,
        ast::Expr::Like { negated, any: false, expr: value, pattern, escape_char } => {
            let matches = like(expr, value, pattern, escape_char.as_deref(), false, scope)?;
            Ok(if *negated { not(matches) } else { matches })
        }
        ast::Expr::ILike { negated, any: false, expr: value, pattern, escape_char } => {
            let matches = like(expr, value, pattern, escape_char.as_deref(), true, scope)?;
            Ok(if *negated { not(matches) } else { matches })
        }
        ast::Expr::Extract { field, expr: value, .. } => days::extract(expr, &field.to_string(), value, scope),
        ast::Expr::Case { operand, conditions, else_result, .. } => {
            let mut values: Vec<Option<&ast::Expr>> = conditions.iter().map(|case| Some(&case.result)).collect();
            values.push(else_result.as_deref());
            let mut values = alternatives(&values, scope)?;
            let otherwise = values.pop().expect("there is always one more");
            let condition = |case: &ast::CaseWhen| match operand {
                Some(operand) => comparison(operand, Comparison::Eq, &case.condition, scope),
                None => decided(&case.condition, true, scope),
            };
            let conditions: Vec<Expr> = conditions.iter().map(condition).collect::<Result<_>>()?;
            first_true(conditions.into_iter().zip(values).collect(), otherwise)
        }
        ast::Expr::SimilarTo { negated, expr: value, pattern, escape_char } => {
            let matches = texts::similar(expr, value, pattern, escape_char.as_deref(), scope)?;
            Ok(if *negated { not(matches) } else { matches })
        }
        // As in PostgreSQL. In DuckDB, that's a number in quotes, which hardly anybody writes.
        ast::Expr::Substring { expr: value, substring_from: Some(pattern), substring_for: None, .. } if constant_text(pattern).is_some() || expression(pattern, scope).is_ok_and(|pattern| pattern.ty == Type::Text) => {
            texts::matched(expr, value, pattern, scope)
        }
        ast::Expr::Substring { expr: value, substring_from, substring_for, .. } => {
            let value = blobs::or_text(expr, value, scope)?;
            let start = substring_from.as_ref().map_or(Ok(Expr::constant(1, Type::Int64)), |start| whole_number(expr, start, scope))?;
            let len = substring_for.as_ref().map(|len| whole_number(expr, len, scope)).transpose()?;
            types::substring(value, start, len)
        }
        ast::Expr::Trim { trim_where, trim_what, expr: value, trim_characters } => {
            let characters = match (trim_what, trim_characters.as_deref()) {
                (Some(characters), None) => Some(&**characters),
                (None, Some([characters])) => Some(characters),
                (None, None) => None,
                _ => return unsupported(expr),
            };
            let sides = [*trim_where != Some(TrimWhereField::Trailing), *trim_where != Some(TrimWhereField::Leading)];
            trim(expr, value, characters, sides, scope)
        }
        ast::Expr::Overlay { expr: value, overlay_what, overlay_from, overlay_for } => texts::overlaid(expr, [value, overlay_what, overlay_from], overlay_for.as_deref(), scope),
        ast::Expr::Position { expr: needle, r#in: value } => Ok(Expr::of_row(RowFunction::Position, vec![text(expr, value, scope)?, text(expr, needle, scope)?])),
        ast::Expr::Floor { expr: value, field: CeilFloorKind::DateTimeField(DateTimeField::NoDateTime) } => types::whole(expression(value, scope)?, false),
        ast::Expr::Ceil { expr: value, field: CeilFloorKind::DateTimeField(DateTimeField::NoDateTime) } => types::whole(expression(value, scope)?, true),
        ast::Expr::Function(function) => self::function(expr, function, scope),
        ast::Expr::Dictionary(fields) => structs::literal(fields, scope),
        ast::Expr::Map(map) => maps::literal(&map.entries, scope),
        ast::Expr::Tuple(values) => structs::row(values, scope),
        ast::Expr::Array(ast::Array { elem, .. }) => lists::make(alternatives(&elem.iter().map(Some).collect::<Vec<_>>(), scope)?),
        ast::Expr::AnyOp { left, compare_op, right, .. } if let (Some(op), false) = (subqueries::comparison(compare_op), subqueries::is_about_subquery(expr)) => {
            let list = expression(right, scope)?;
            lists::any(left, op, list, scope)
        }
        // It holds for all values if the opposite doesn't for any of them.
        ast::Expr::AllOp { left, compare_op, right } if let (Some(op), false) = (subqueries::comparison(compare_op), subqueries::is_about_subquery(expr)) => {
            let list = expression(right, scope)?;
            Ok(not(lists::any(left, op.negated(), list, scope)?))
        }
        ast::Expr::Subquery(_) | ast::Expr::Exists { .. } | ast::Expr::In { target: InTarget::Subquery(_), .. } | ast::Expr::AnyOp { .. } | ast::Expr::AllOp { .. } => {
            subqueries::value(expr, scope)
        }
        ast::Expr::IsNull(value) => Ok(expression(value, scope)?.is_null()),
        ast::Expr::IsJson { expr: value, kind, unique_keys: None | Some(ast::JsonKeyUniqueness::WithoutUniqueKeys), negated } => {
            let is_json = json::is_json(expr, value, *kind, scope)?;
            Ok(if *negated { is_json.negated() } else { is_json })
        }
        ast::Expr::IsNotNull(value) => Ok(not(expression(value, scope)?.is_null())),
        // For conditions, that's another word for it.
        ast::Expr::IsUnknown(value) => Ok(predicate(value, scope)?.is_null()),
        ast::Expr::IsNotUnknown(value) => Ok(not(predicate(value, scope)?.is_null())),
        ast::Expr::IsTrue(value) => Ok(certain(decided(value, true, scope)?)),
        ast::Expr::IsNotTrue(value) => Ok(not(certain(decided(value, true, scope)?))),
        ast::Expr::IsFalse(value) => Ok(certain(not(decided(value, false, scope)?))),
        ast::Expr::IsNotFalse(value) => Ok(not(certain(not(decided(value, false, scope)?)))),
        ast::Expr::IsNotDistinctFrom(left, right) => distinct(left, Comparison::Eq, right, scope),
        ast::Expr::IsDistinctFrom(left, right) => distinct(left, Comparison::Ne, right, scope),
        ast::Expr::Cast { kind: CastKind::Cast | CastKind::DoubleColon, expr: value, data_type, format: None } => {
            let ty = sql_type(data_type, scope)?;
            match string(value) {
                Some(text) if !(ty.is_text() || ty.is_composite()) || intervals::is_interval(ty) => literal_of(text, ty),
                _ => types::cast(exact(value, scope)?, ty),
            }
        }
        ast::Expr::Cast { kind: CastKind::TryCast | CastKind::SafeCast, expr: value, data_type, format: None } => types::try_cast(exact(value, scope)?, sql_type(data_type, scope)?),
        // Texts are ordered by their bytes.
        ast::Expr::Collate { expr: value, collation } if ["c", "posix", "ucs_basic"].contains(&&collation.to_string().replace('"', "").to_lowercase()[..]) => expression(value, scope),
        ast::Expr::AtTimeZone { timestamp, time_zone } => match constant_text(time_zone) {
            Some(zone) => zones::at_time_zone(expr, &zone, timestamp, scope),
            None if is_null(time_zone) => Ok(Expr::null(Type::Timestamp)),
            None => unsupported(format!("`{expr}`, because the time zone isn't a constant")),
        },
        _ => unsupported(expr),
    }
}

/// The value of the first condition that's true, or the last one.
pub fn first_true(cases: Vec<(Expr, Expr)>, otherwise: Expr) -> Result<Expr> {
    if let Some(text) = Expr::choice(&cases, &otherwise) {
        return Ok(text);
    }
    cases.into_iter().rev().try_fold(otherwise, |rest, (condition, value)| checked_size(Expr::case_if_needed(condition, value, rest)))
}

fn binary(expr: &ast::Expr, left: &ast::Expr, op: &BinaryOperator, right: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let of_bits = match op {
        BinaryOperator::BitwiseAnd => Some(Arithmetic::And),
        BinaryOperator::BitwiseOr => Some(Arithmetic::Or),
        BinaryOperator::PGBitwiseXor => Some(Arithmetic::Xor),
        BinaryOperator::PGBitwiseShiftLeft => Some(Arithmetic::ShiftLeft),
        BinaryOperator::PGBitwiseShiftRight => Some(Arithmetic::ShiftRight),
        _ => None,
    };
    if let Some(op) = of_bits {
        return integers::of_bits(op, exact(left, scope)?, exact(right, scope)?);
    }
    let mut arithmetic = |op| {
        let [left, right] = numbers_without_quotes([left, right], [exact(left, scope)?, exact(right, scope)?])?;
        types::arithmetic(op, left, right)
    };
    let op = match op {
        BinaryOperator::Arrow => return json::access(expr, left, right, Form::Json, scope),
        BinaryOperator::LongArrow => return json::access(expr, left, right, Form::Text, scope),
        BinaryOperator::HashArrow => return json::at_keys(expr, left, std::slice::from_ref(right), Form::Json, scope),
        BinaryOperator::HashLongArrow => return json::at_keys(expr, left, std::slice::from_ref(right), Form::Text, scope),
        BinaryOperator::PGStartsWith => return texts::contains(expr, [left, right], [true, false], scope),
        BinaryOperator::Overlaps => return days::overlaps(expr, [left, right], scope),
        BinaryOperator::HashMinus => return changing_json::without_path(expr, left, right, scope),
        BinaryOperator::AtQuestion => return json::exists(expr, left, right, scope),
        BinaryOperator::AtAt => return json::matches(expr, left, right, scope),
        BinaryOperator::PGOverlap => return list_functions::overlap(expr, left, right, scope),
        BinaryOperator::AtArrow => return list_functions::contains(expr, left, right, scope),
        _ if let Some((function, is_opposite)) = arrays::operator(op) => return list_functions::how_far(expr, [left, right], (function, is_opposite), scope),
        BinaryOperator::ArrowAt => return list_functions::contains(expr, right, left, scope),
        BinaryOperator::Question | BinaryOperator::QuestionPipe => return json::has_keys(expr, left, right, false, scope),
        BinaryOperator::QuestionAnd => return json::has_keys(expr, left, right, true, scope),
        BinaryOperator::DuckIntegerDivide => return arithmetic(Arithmetic::Divide),
        BinaryOperator::Modulo => return arithmetic(Arithmetic::Remainder),
        // The parser has another name for `^`.
        BinaryOperator::BitwiseXor => return types::power(expression(left, scope)?, expression(right, scope)?),
        BinaryOperator::And => return Ok(types::and(predicate(left, scope)?, predicate(right, scope)?)),
        BinaryOperator::Or => return Ok(types::or(predicate(left, scope)?, predicate(right, scope)?)),
        BinaryOperator::StringConcat => {
            let sides = [exact(left, scope)?, exact(right, scope)?].map(arrays::as_list);
            let is_list = sides.iter().any(|side| lists::values_of(side.ty).is_some());
            let sides = if is_list { sides } else { sides.map(Expr::without_small) };
            if let Some(joined) = changing_json::join(&sides[0], &sides[1]) {
                return Ok(joined);
            }
            let [first, second] = if is_list { sides } else { blobs::next_to_each_other([left, right], sides)? };
            return match is_list {
                false if first.ty == Type::Blob && second.ty == Type::Blob => Ok(blobs::joined(vec![first, second])),
                false => types::concat(vec![first, second]),
                // Nothing says what a null without a type is, so it's a list, as in PostgreSQL.
                true if is_null(left) || is_null(right) => lists::both(first, second),
                true => lists::concat(first, second),
            };
        }
        BinaryOperator::Eq => Comparison::Eq,
        BinaryOperator::NotEq => Comparison::Ne,
        BinaryOperator::Lt => Comparison::Lt,
        BinaryOperator::LtEq => Comparison::Le,
        BinaryOperator::Gt => Comparison::Gt,
        BinaryOperator::GtEq => Comparison::Ge,
        BinaryOperator::PGLikeMatch => return like(expr, left, right, None, false, scope),
        BinaryOperator::PGILikeMatch => return like(expr, left, right, None, true, scope),
        BinaryOperator::PGNotLikeMatch => return like(expr, left, right, None, false, scope).map(not),
        BinaryOperator::PGNotILikeMatch => return like(expr, left, right, None, true, scope).map(not),
        BinaryOperator::PGRegexMatch => return regex_operator(expr, left, right, "", scope),
        BinaryOperator::PGRegexIMatch => return regex_operator(expr, left, right, "i", scope),
        BinaryOperator::PGRegexNotMatch => return regex_operator(expr, left, right, "", scope).map(not),
        BinaryOperator::PGRegexNotIMatch => return regex_operator(expr, left, right, "i", scope).map(not),
        _ => return unsupported(expr),
    };
    comparison(left, op, right, scope)
}

pub fn like(expr: &ast::Expr, value: &ast::Expr, pattern: &ast::Expr, escape: Option<&ast::Expr>, ignores_case: bool, scope: &mut dyn Scope) -> Result<Expr> {
    let (value, pattern) = (text(expr, value, scope)?, text(expr, pattern, scope)?);
    let Some(escape) = escape else { return Ok(Expr::like(value, pattern, Some('\\'), ignores_case)) };
    if is_null(escape) {
        return Ok(Expr::null(Type::Boolean));
    }
    let Some(escape) = constant_text(escape) else { return unsupported(format!("`{expr}`, because the escape character isn't a constant")) };
    let mut chars = escape.chars();
    let (first, None) = (chars.next(), chars.next()) else { return unsupported(format!("`{expr}`, because there can only be one escape character")) };
    let matches = Expr::like(value, pattern.clone(), first, ignores_case);
    first.map_or(Ok(matches.clone()), |escape| types::unless_escaped_end(&pattern, escape, matches))
}

/// Whether a text matches a regular expression.
fn matches_regex(expr: &ast::Expr, value: &ast::Expr, pattern: &str, options: &str, scope: &mut dyn Scope) -> Result<Expr> {
    let value = text(expr, value, scope)?;
    let (at_start, rest) = pattern.strip_prefix('^').map_or((false, pattern), |rest| (true, rest));
    let (at_end, rest) = rest.strip_suffix('$').map_or((false, rest), |rest| (true, rest));
    if options.is_empty() && !rest.contains(|char| r"\.+*?()|[]{}^$".contains(char)) {
        return Ok(Expr::of_row(RowFunction::Like(CalculatedLike::containing(at_start, at_end)), vec![value, Expr::text(rest.as_bytes())]));
    }
    let regex = Regex::matches(pattern, options).or_else(|reason| invalid(pattern, reason))?;
    Ok(Expr::of_text(TextFunction::Regex(regex.into()), value))
}

/// The same, or something that's made from the matches, with a pattern that may be calculated. `others` are the pattern, and maybe what takes the place of a match.
pub fn of_regex(expr: &ast::Expr, value: &ast::Expr, others: &[&ast::Expr], calculated: std::result::Result<CalculatedRegex, String>, scope: &mut dyn Scope) -> Result<Expr> {
    let texts: Vec<Expr> = [value].into_iter().chain(others.iter().copied()).map(|value| text(expr, value, scope)).collect::<Result<_>>()?;
    let calculated = calculated.map_err(|reason| Error::Unsupported(format!("`{expr}`: {reason}")))?;
    if let Some(constants) = others.iter().map(|other| constant_text(other)).collect::<Option<Vec<String>>>() {
        // Then nobody has to wait for a row to find out that it's broken. The value of a subquery is different, because there may be no row that needs it.
        let bytes: Vec<&[u8]> = constants.iter().map(|text| text.as_bytes()).collect();
        calculated.regex(&bytes).or_else(|reason| invalid(&constants[0], reason))?;
    }
    Ok(Expr::of_row(RowFunction::Regex(calculated), texts))
}

/// Whether a text matches a regular expression.
fn regex_operator(expr: &ast::Expr, value: &ast::Expr, pattern: &ast::Expr, options: &str, scope: &mut dyn Scope) -> Result<Expr> {
    match constant_text(pattern) {
        Some(pattern) => matches_regex(expr, value, &pattern, options, scope),
        None => of_regex(expr, value, &[pattern], CalculatedRegex::matches(options), scope),
    }
}

fn function(expr: &ast::Expr, function: &ast::Function, scope: &mut dyn Scope) -> Result<Expr> {
    if function.over.is_some() {
        return windows::value(expr, scope);
    }
    let name = function.name.to_string().to_lowercase();
    if unnest::is_unnest(expr) {
        return unnest::value(expr, scope);
    }
    if name == "array" && let FunctionArguments::Subquery(_) = function.args {
        return unsupported(format!("`{expr}`, because it needs a single column, and with `DISTINCT`, the order can only be about that"));
    }
    // Some come without brackets.
    let is_only_name = matches!(function.args, FunctionArguments::None);
    let arguments: Vec<ast::Expr> = match &name[..] {
        _ if is_only_name => vec![],
        "json_object" if let Some(arguments) = making_json::with_keys(function) => arguments,
        "make_interval" => intervals::arguments_by_name(expr, function)?,
        _ if let Some(value) = structs::with_names(expr, &name, function, scope) => return value,
        _ => unnamed_arguments(expr, function)?.into_iter().cloned().collect(),
    };
    match (&name[..], &arguments[..]) {
        ("btrim" | "ltrim" | "rtrim", [text, characters @ ..]) if characters.len() <= 1 => trim(expr, text, characters.first(), [name != "rtrim", name != "ltrim"], scope),
        ("initcap", [text]) => of_text(expr, TextFunction::Capitalize, text, scope),
        ("reverse", [text]) => of_text(expr, TextFunction::Reverse, text, scope),
        ("generate_series" | "range", _) => Series::new(expr, scope)?.list(),
        ("typeof", [value]) => {
            let value = exact(value, scope)?;
            Ok(Expr::text(if types::is_null(&value) && !types::is_typed_null(&value) { "\"NULL\"".into() } else { value.ty.name() }.as_bytes()))
        }
        ("setseed", [value]) => random::set_seed(expr, value),
        ("isinf" | "isfinite", [value]) => {
            let days = expression(value, scope)?;
            if !types::is_moment(days.ty) {
                return expression(&filled(if name == "isinf" { "abs(a) = 'inf'::DOUBLE" } else { "abs(a) < 'inf'::DOUBLE" }, &[("a", value)]), scope);
            }
            Ok(if name == "isinf" { days.is_infinite() } else { not(days.is_infinite()) })
        }
        ("make_interval", [years, months, weeks, days, hours, minutes, seconds]) => {
            let values = [("a", years), ("b", months), ("c", weeks), ("d", days), ("e", hours), ("f", minutes), ("g", seconds)];
            expression(&filled("to_years(a) + to_months(b) + to_days(7 * c + d) + to_hours(e) + to_minutes(f) + to_seconds(g)", &values), scope)
        }
        ("try", [value]) => tries::value(expr, value, scope),
        (name, _) if random::is_internal(name) => random::value(name, &arguments, scope),
        ("hash", [_, ..]) => types::hash(arguments.iter().map(|value| expression(value, scope)).collect::<Result<_>>()?),
        ("strpos" | "instr", [text, needle]) => {
            let texts = [text, needle].map(|value| self::text(expr, value, scope));
            Ok(Expr::of_row(RowFunction::Position, texts.into_iter().collect::<Result<_>>()?))
        }
        ("replace", [_, _, _]) => {
            let texts = arguments.iter().map(|value| text(expr, value, scope)).collect::<Result<_>>()?;
            Ok(Expr::of_row(RowFunction::Replace, texts))
        }
        ("split_part", [value, delimiter, number]) => {
            let values = [text(expr, value, scope)?, text(expr, delimiter, scope)?];
            types::split_part(values, whole_number(expr, number, scope)?)
        }
        ("left" | "right", [value, count]) => {
            let (value, count) = (text(expr, value, scope)?, whole_number(expr, count, scope)?);
            if name == "left" { types::left(value, count) } else { types::right(value, count) }
        }
        ("repeat", [value, count]) => types::repeated(text(expr, value, scope)?, whole_number(expr, count, scope)?),
        ("lpad" | "rpad", [value, len, fill @ ..]) if fill.len() <= 1 => {
            let fill = fill.first().map_or(Ok(Expr::text(b" ")), |fill| text(expr, fill, scope))?;
            types::padded(text(expr, value, scope)?, whole_number(expr, len, scope)?, fill, name == "lpad")
        }
        ("concat_ws", [separator, others @ ..]) if !others.is_empty() => {
            let others = others.iter().filter(|value| !is_null(value)).map(|value| expression(value, scope)).collect::<Result<_>>()?;
            types::concat_with(text(expr, separator, scope)?, others)
        }
        ("greatest" | "least", [_, ..]) => {
            // Null doesn't count.
            let values: Vec<Option<&ast::Expr>> = arguments.iter().filter(|value| !is_null(value)).map(Some).collect();
            let values = alternatives(&values, scope)?;
            let mut values = values.into_iter();
            let Some(first) = values.next() else { return Ok(Expr::null(Type::Int32)) };
            values.try_fold(first, |a, b| lists::extreme(name == "greatest", a, b))
        }
        ("cardinality" | "len" | "length" | "array_length" | "list_length" | "array_size", [list, dimension @ ..]) if dimension.len() <= 1 && let Some(list) = list_argument(list, scope)? => {
            let is_flat = lists::values_of(list.ty).is_some_and(|of| lists::values_of(of).is_none());
            match dimension.first().map(integer) {
                None => Ok(lists::length(list)),
                Some(Some(1)) if name == "array_length" => Ok(lists::length(list)),
                // As in PostgreSQL and DataFusion. There's nothing in any other one.
                Some(Some(_)) if name == "array_length" && is_flat => Ok(Expr::null(Type::Int64)),
                _ => unsupported(format!("`{expr}`, because lists only have one dimension")),
            }
        }
        ("array_contains" | "list_contains" | "array_has" | "list_has", [list, value]) if let Some(list) = list_argument(list, scope)? => lists::contains(list, value, scope),
        ("contains", [list, value]) if let Some(list) = list_argument(list, scope)? => lists::contains(list, value, scope),
        ("contains" | "starts_with" | "ends_with" | "prefix" | "suffix", [value, part]) => {
            texts::contains(expr, [value, part], [["starts_with", "prefix"], ["ends_with", "suffix"]].map(|names| names.contains(&&name[..])), scope)
        }
        ("array_position" | "list_position" | "array_indexof" | "list_indexof", [list, value]) if let Some(list) = list_argument(list, scope)? => lists::position(list, value, scope),
        ("array_append" | "list_append" | "array_push_back", [list, value]) => lists::with_value(exact(list, scope)?, exact(value, scope)?, false),
        ("array_prepend" | "list_prepend", [value, list]) => lists::with_value(exact(list, scope)?, exact(value, scope)?, true),
        ("array_cat" | "array_concat" | "list_cat" | "list_concat", [first, others @ ..]) => {
            others.iter().try_fold(exact(first, scope)?, |list, other| lists::both(list, exact(other, scope)?))
        }
        ("array_to_string", [list, separator, null @ ..]) if null.len() <= 1 && let Some(list) = list_argument(list, scope)? => {
            let (null, separator) = (null.first().filter(|null| !is_null(null)), constant_text(separator));
            let (Some(separator), true) = (separator, null.is_none_or(|null| constant_text(null).is_some())) else { return unsupported(format!("`{expr}`, because only a constant can be between the values")) };
            lists::to_string(list, &separator, null.and_then(constant_text).as_deref())
        }
        ("string_to_array", [value, separator, null @ ..]) if null.len() <= 1 => {
            let (null, constant) = (null.first().filter(|null| !is_null(null)), constant_text(separator));
            if constant.is_none() && !is_null(separator) || null.is_some_and(|null| constant_text(null).is_none()) {
                return unsupported(format!("`{expr}`, because only a constant can split a text"));
            }
            Ok(lists::of_string(text(expr, value, scope)?, constant.as_deref().map(str::as_bytes), null.and_then(constant_text).as_deref().map(str::as_bytes)))
        }
        // In characters, or in bytes.
        ("length" | "len" | "char_length" | "character_length", [text]) => of_text(expr, TextFunction::Characters, text, scope),
        ("upper" | "ucase", [text]) => of_text(expr, TextFunction::Case(Case::Upper), text, scope),
        ("lower" | "lcase", [text]) => of_text(expr, TextFunction::Case(Case::Lower), text, scope),
        ("strip_accents", [text]) => of_text(expr, TextFunction::Case(Case::WithoutAccents), text, scope),
        ("format" | "printf", _) => printed::value(expr, &name, &arguments, scope),
        ("coalesce" | "ifnull", [_, ..]) => {
            // Null makes no difference.
            let values: Vec<Option<&ast::Expr>> = arguments.iter().filter(|value| !is_null(value)).map(Some).collect();
            let mut values = alternatives(&values, scope)?;
            let Some(last) = values.pop() else { return Ok(types::first_present(vec![])) };
            let can_grow = values.iter().chain([&last]).any(Expr::repeats_conditions);
            values.into_iter().rev().try_fold(last, |rest, value| {
                let value = lists::before_empty(value, &rest).or_else(rest);
                if can_grow { checked_size(value) } else { Ok(value) }
            })
        }
        ("concat", [_, ..]) => {
            // Unlike for `||`, null is the same as an empty string.
            let part = |part: &&ast::Expr| -> Result<Expr> {
                let text = types::cast(expression(part, scope)?, Type::Text)?;
                Ok(types::first_present(vec![text, Expr::text(b"")]))
            };
            types::concat(arguments.iter().filter(|part| !is_null(part)).collect::<Vec<_>>().iter().map(part).collect::<Result<_>>()?)
        }
        ("if", [condition, then, otherwise]) => {
            let mut values = alternatives(&[Some(then), Some(otherwise)], scope)?.into_iter();
            let (then, otherwise) = (values.next().expect("there are two"), values.next().expect("there are two"));
            first_true(vec![(decided(condition, true, scope)?, then)], otherwise)
        }
        ("nullif", [value, other]) => {
            let (condition, value) = (comparison(value, Comparison::Eq, other, scope)?, exact(value, scope)?);
            Ok(Expr::case_if_needed(condition, Expr::null(value.ty), value))
        }
        ("regexp_matches" | "regexp_like", [value, pattern, options @ ..]) if let Some([options]) = strings(options) => regex_operator(expr, value, pattern, &options, scope),
        ("regexp_replace", [value, pattern, with, options @ ..]) if let Some([options]) = strings(options) => of_regex(expr, value, &[pattern, with], CalculatedRegex::replace(&options), scope),
        // A struct with these names for the first groups.
        ("regexp_extract", [value, pattern, ast::Expr::Array(ast::Array { elem: names, .. }), options @ ..]) if let Some([options]) = strings(options) => {
            let field = |(number, name): (usize, &ast::Expr)| {
                let Some(name) = constant_text(name) else { return unsupported(expr) };
                Ok((name, of_regex(expr, value, &[pattern], CalculatedRegex::extract(number + 1, &options), scope)?))
            };
            structs::make(names.iter().enumerate().map(field).collect::<Result<_>>()?)
        }
        ("regexp_extract", [value, pattern, others @ ..]) => {
            // The group comes before the options.
            let (group, options) = others.split_first().map_or((Some(0), others), |(group, options)| (integer(group), options));
            let (Some(group), Some([options])) = (group.and_then(|group| usize::try_from(group).ok()), strings(options)) else { return unsupported(expr) };
            of_regex(expr, value, &[pattern], CalculatedRegex::extract(group, &options), scope)
        }
        ("to_json" | "row_to_json" | "json_quote" | "array_to_json", [value]) => making_json::to_json(making_json::value(value, scope)?),
        ("json_object" | "json_build_object", _) => making_json::object(expr, &arguments, scope),
        ("json_array" | "json_build_array", _) => making_json::array(&arguments, scope),
        ("json_type", _) => json::function(expr, Form::Kind, &arguments, scope),
        ("json_array_length", _) => json::function(expr, Form::Length, &arguments, scope),
        ("json_keys", _) => json::function(expr, Form::Keys(Shape::Object), &arguments, scope),
        ("json_exists", [value, path]) => json::exists(expr, value, path, scope),
        ("json_valid", [value]) => json::is_valid(expr, value, scope),
        ("json_contains", [value, wanted]) => json::contains(expr, value, wanted, scope),
        ("json_value", [value, path]) => json::simple_value(expr, value, path, scope),
        ("json_query", [value, path]) => json::access(expr, value, path, Form::Json, scope),
        ("json_extract", [value, path]) => json::access(expr, value, path, Form::Json, scope),
        ("json_extract_string", [value, path]) => json::access(expr, value, path, Form::Text, scope),
        _ if name.starts_with("json") && let Some(result) = changing_json::function(expr, &name, &arguments, scope) => result,
        _ if let Some(function) = name.strip_prefix("json_") && let Some(result) = json::of_postgres(expr, function, &arguments, scope) => result,
        _ if let Some(result) = structs::function(expr, &name, &arguments, scope) => result,
        ("abs", [value]) => types::absolute(exact(value, scope)?),
        ("xor", [left, right]) => integers::of_bits(Arithmetic::Xor, exact(left, scope)?, exact(right, scope)?),
        ("to_hex", [value]) => integers::as_digits(expression(value, scope)?, 4),
        // As in DuckDB, MySQL and Spark, it also takes texts and bytes, and has large letters. PostgreSQL and DataFusion only have the other one.
        ("hex", [value]) => {
            let is_text = matches!(expression(value, scope)?.ty, Type::Text | Type::Blob);
            expression(&filled(if is_text { "upper(encode(v, 'hex'))" } else { "upper(to_hex(v))" }, &[("v", value)]), scope)
        }
        ("to_binary" | "to_bin" | "bin", [value]) => integers::as_digits(expression(value, scope)?, 1),
        ("bit_count", [value]) => integers::count_bits(exact(value, scope)?),
        ("round", [value]) => types::rounded(expression(value, scope)?, 0),
        ("round" | "trunc", [value, digits]) if is_null(digits) => Ok(Expr::null(expression(value, scope)?.ty)),
        ("round", [value, digits]) if let Some(digits) = integer(digits).and_then(|digits| i32::try_from(digits).ok()) => types::rounded(expression(value, scope)?, digits),
        ("trunc", [value]) => types::truncated(expression(value, scope)?, 0),
        ("trunc", [value, digits]) if let Some(digits) = integer(digits).and_then(|digits| i32::try_from(digits).ok()) => types::truncated(expression(value, scope)?, digits),
        ("ceiling", [value]) => types::whole(expression(value, scope)?, true),
        _ if let Some(result) = math::function(expr, &name, &arguments, scope) => result,
        _ if let Some(result) = texts::function(expr, &name, &arguments, scope) => result,
        _ if let Some(result) = uuids::function(expr, &name, &arguments, scope) => result,
        _ if let Some(result) = maps::function(expr, &name, &arguments, scope) => result,
        _ if let Some(result) = lambda::function(expr, &name, &arguments, scope) => result,
        _ if let Some(result) = list_functions::function(expr, &name, &arguments, scope) => result,
        _ => days::function(expr, &name, &arguments, scope),
    }
}

/// The arguments of a function. Nothing else may be in there, as for aggregates.
pub fn unnamed_arguments<'a>(expr: &ast::Expr, function: &'a ast::Function) -> Result<Vec<&'a ast::Expr>> {
    // With all fields, so that there can't be another one that nobody looks at.
    let ast::Function { name: _, uses_odbc_syntax: false, parameters: FunctionArguments::None, args: FunctionArguments::List(list), within_group, filter: None, null_treatment: None, over: None } = function else {
        return unsupported(expr);
    };
    let ast::FunctionArgumentList { duplicate_treatment: None, args, clauses } = list else { return unsupported(expr) };
    if !within_group.is_empty() || !clauses.is_empty() {
        return unsupported(expr);
    }
    let argument = |argument: &'a FunctionArg| if let FunctionArg::Unnamed(FunctionArgExpr::Expr(argument)) = argument { Some(argument) } else { None };
    args.iter().map(argument).collect::<Option<_>>().map_or_else(|| unsupported(expr), Ok)
}

/// An argument, if it's a list.
fn list_argument(argument: &ast::Expr, scope: &mut dyn Scope) -> Result<Option<Expr>> {
    let value = expression(argument, scope)?;
    Ok(lists::values_of(value.ty).map(|_| value))
}

/// These arguments, if they are constant texts. The last one can be left out, and is empty then.
fn strings<const N: usize>(arguments: &[ast::Expr]) -> Option<[String; N]> {
    let mut texts = arguments.iter().map(constant_text).collect::<Option<Vec<String>>>()?;
    texts.extend((texts.len() + 1 == N).then(String::new));
    texts.try_into().ok()
}

pub fn invalid<T>(pattern: &str, reason: String) -> Result<T> {
    unsupported(format!("the regular expression `{pattern}`: {reason}"))
}

/// Values of which one is picked. Strings between dates or timestamps are such as well.
pub fn alternatives(values: &[Option<&ast::Expr>], scope: &mut dyn Scope) -> Result<Vec<Expr>> {
    let mut results = vec![];
    for value in values {
        results.push(value.filter(|value| !is_null(value)).map(|value| exact(value, scope)).transpose()?);
    }
    if let Some(ty) = results.iter().flatten().map(|value| value.ty).find(|ty| types::is_time(*ty)) {
        for (value, result) in values.iter().zip(&mut results) {
            if let Some(value) = value && let Some(text) = string(value) {
                *result = Some(day_next_to(text, ty)?);
            }
        }
    }
    let is_text = |value: &Option<&ast::Expr>| value.is_some_and(|value| string(value).is_some());
    let others = || values.iter().zip(&results).filter(|(value, _)| !is_text(value)).filter_map(|(_, result)| result.as_ref());
    // Whether a value is known to be null depends on the data, so it has the same say if its type is known.
    if let Some(ty) = others().find(|value| !types::is_null(value)).or_else(|| others().find(|value| types::is_typed_null(value))).map(|value| value.ty) {
        for (value, result) in values.iter().zip(&mut results) {
            if let Some(Side::Value(number)) = value.and_then(string).map(|text| without_quotes(text, ty)).transpose()?.flatten() {
                *result = Some(number);
            }
        }
    }
    types::alternatives(results)
}

pub fn is_null(expr: &ast::Expr) -> bool {
    matches!(expr, ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::Null, .. }))
}

pub fn of_text(expr: &ast::Expr, function: TextFunction, text: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let value = expression(text, scope)?;
    if types::is_null(&value) {
        return Ok(Expr::null(function.ty()));
    }
    match function {
        // The number of characters of a text, and of bytes otherwise.
        TextFunction::Characters if value.ty == Type::Blob => Ok(Expr::of_text(TextFunction::Length, value)),
        TextFunction::Length | TextFunction::Digest(_) if value.ty == Type::Blob => Ok(Expr::of_text(function, value)),
        _ if value.ty.is_string() => Ok(Expr::of_text(function, value)),
        _ => no_text(expr, value.ty),
    }
}

/// A text, or null.
pub fn text(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let value = expression(value, scope)?;
    if types::is_null(&value) {
        return Ok(Expr::null(Type::Text));
    }
    if value.ty.is_string() { Ok(value.as_text(Type::Text)) } else { no_text(expr, value.ty) }
}

/// Something needs a text, but gets another type.
pub fn no_text(expr: &ast::Expr, ty: Type) -> Result<Expr> {
    match ty {
        Type::Blob => unsupported(format!("`{expr}`, because it's for texts, and that's a {ty}. `decode(b)` makes a text of it, if it's valid UTF-8, and `hex(b)` its digits")),
        Type::Uuid => unsupported(format!("`{expr}`, because it's for texts, and that's a {ty}. `id::VARCHAR` makes a text of it")),
        _ => unsupported(expr),
    }
}

/// A whole number, or null.
pub fn whole_number(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let value = expression(value, scope)?;
    if matches!(value.ty, Type::Int32 | Type::Int64) { types::cast(value, Type::Int64) } else { unsupported(expr) }
}

/// Without some characters at the start, the end or both. These are spaces if there's nothing else.
fn trim(expr: &ast::Expr, value: &ast::Expr, characters: Option<&ast::Expr>, [start, end]: [bool; 2], scope: &mut dyn Scope) -> Result<Expr> {
    let value = text(expr, value, scope)?;
    let characters = characters.map_or(Ok(Expr::text(b" ")), |characters| text(expr, characters, scope))?;
    match &characters.kind {
        ExprKind::Null => Ok(characters),
        ExprKind::Text(characters) => {
            let characters = String::from_utf8_lossy(characters.bytes());
            Ok(match Trim::new(&characters, start, end) {
                Some(trim) => Expr::of_text(TextFunction::Trim(trim), value),
                None => value,
            })
        }
        _ => unsupported(format!("`{expr}`, because the characters aren't a constant")),
    }
}

/// A condition that's false instead of null.
pub fn certain(condition: Expr) -> Expr {
    let [no, yes] = [0, 1].map(|value| Expr::constant(value, Type::Boolean));
    Expr::case(condition, yes, no)
}

/// An expression that is true or false.
pub fn predicate(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let predicate = json::as_condition(expression(expr, scope)?);
    if types::is_null(&predicate) {
        return Ok(Expr::null(Type::Boolean));
    }
    if let Some(text) = string(expr) {
        return literal_of(text, Type::Boolean);
    }
    if predicate.ty == Type::Boolean { Ok(predicate) } else { unsupported(format!("`{expr}` as a condition")) }
}

/// The same for a row that's only kept if it's true, so whether it's false or null makes no difference.
pub fn passes(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    decided(expr, true, scope).map(|condition| condition.as_filter())
}

/// The same if all that matters is whether it's true, or whether it's false. Then less of it is needed: in `a AND b`, nobody needs `b` if `a` is null.
fn decided(expr: &ast::Expr, wanted: bool, scope: &mut dyn Scope) -> Result<Expr> {
    let is_made_of_others = matches!(
        expr,
        ast::Expr::Nested(_) | ast::Expr::UnaryOp { op: UnaryOperator::Not, .. } | ast::Expr::BinaryOp { op: BinaryOperator::And | BinaryOperator::Or, .. }
    );
    // All of it can also be a column.
    if !is_made_of_others || json::column(expr, scope)?.is_some() {
        return predicate(expr, scope);
    }
    match expr {
        ast::Expr::Nested(inner) => decided(inner, wanted, scope),
        ast::Expr::UnaryOp { expr: inner, .. } => decided(inner, !wanted, scope).map(not),
        ast::Expr::BinaryOp { left, op, right } => {
            let (left, right) = (decided(left, wanted, scope)?, decided(right, wanted, scope)?);
            let condition = match (op, wanted) {
                (BinaryOperator::And, true) => types::and_if_true(left, right),
                (BinaryOperator::And, false) => types::and(left, right),
                (_, true) => types::or(left, right),
                (_, false) => types::or_if_false(left, right),
            };
            if condition.repeats_conditions() { checked_size(condition) } else { Ok(condition) }
        }
        _ => unreachable!("it's one of these"),
    }
}

pub fn not(predicate: Expr) -> Expr {
    match predicate.kind {
        ExprKind::Compare { op, left, right } => Expr::compare(op.negated(), *left, *right),
        ExprKind::Not(inner) => *inner,
        ExprKind::Null => predicate,
        _ => predicate.negated(),
    }
}

/// One side of a comparison, where a few more things are allowed than elsewhere.
enum Side<'a> {
    Value(Expr),
    /// An integer with more than 64 bits.
    Huge(i128),
    /// A string, which becomes a date, a timestamp or an interval if it's compared with one.
    String(&'a ast::Expr, &'a ast::Value),
}

fn side<'a>(expr: &'a ast::Expr, scope: &mut dyn Scope) -> Result<Side<'a>> {
    if let Some(value) = string(expr) {
        return Ok(Side::String(expr, value));
    }
    if let Some(number) = integer(expr).filter(|number| i64::try_from(number.abs()).is_err()) {
        return Ok(Side::Huge(number));
    }
    Ok(Side::Value(intervals::timed(expr, scope)?.for_comparison()))
}

/// A constant text next to something with this type. If that's a number, a boolean, a UUID or bytes, it's one as well, as if there were no quotes. So `x = '1'` works like `x = 1`.
fn without_quotes(text: &ast::Value, ty: Type) -> Result<Option<Side<'static>>> {
    let ast::Value::SingleQuotedString(written) = text else { return Ok(None) };
    if ty.is_float() || ty == Type::Boolean {
        return literal_of(text, ty).map(|value| Some(Side::Value(value)));
    }
    if matches!(ty, Type::Blob | Type::Uuid) {
        return types::cast(Expr::text(written.as_bytes()), ty).map(|value| Some(Side::Value(value)));
    }
    if !types::is_exact_number(ty.without_small()) {
        return Ok(None);
    }
    let written = written.trim();
    let (digits, is_negative) = written.strip_prefix('-').map_or((written.strip_prefix('+').unwrap_or(written), false), |digits| (digits, true));
    let is_possible = digits.starts_with(|char: char| char.is_ascii_digit() || char == '.') && digits.contains(|char: char| char.is_ascii_digit());
    if let Some(number) = digits.parse::<i128>().ok().filter(|number| is_possible && i64::try_from(*number).is_err()) {
        return Ok(Some(Side::Huge(if is_negative { -number } else { number })));
    }
    let value = number(digits).filter(|_| is_possible).ok_or_else(|| Error::NotConverted(cannot_convert(written.as_bytes(), ty)))?;
    let value = if is_negative { types::negative(value)? } else { value };
    // If it fits, a whole number gets the same type.
    let same = if matches!(ty, Type::Small(_) | Type::Int64) && types::scale(value.ty) == 0 && !value.ty.is_float() { types::cast(value.clone(), ty).ok() } else { None };
    Ok(Some(Side::Value(same.unwrap_or(value))))
}

/// The same for both sides of a calculation, given how they are written and their values. Dates and others know what to do with a text.
pub fn numbers_without_quotes(written: [&ast::Expr; 2], [left, right]: [Expr; 2]) -> Result<[Expr; 2]> {
    let number = |text: &ast::Expr, other: &Expr| match string(text).filter(|_| other.ty != Type::Boolean) {
        Some(text) => without_quotes(text, other.ty).map(|side| if let Some(Side::Value(number)) = side { Some(number) } else { None }),
        None => Ok(None),
    };
    let [first, second] = [number(written[0], &right)?, number(written[1], &left)?];
    Ok([first.unwrap_or(left), second.unwrap_or(right)])
}

/// Both sides of something that needs the same type for them.
fn alike<'a>(sides: (Side<'a>, Side<'a>)) -> Result<(Side<'a>, Side<'a>)> {
    let next_to = |text: &ast::Value, other: &Side| match other {
        Side::Value(value) if types::is_null(value) => Ok(None),
        Side::Value(value) => without_quotes(text, value.ty),
        Side::Huge(_) => without_quotes(text, Type::Int64),
        Side::String(..) => Ok(None),
    };
    Ok(match &sides {
        (Side::String(_, text), other) if let Some(side) = next_to(text, other)? => (side, sides.1),
        (other, Side::String(_, text)) if let Some(side) = next_to(text, other)? => (sides.0, side),
        _ => sides,
    })
}

fn comparison(left: &ast::Expr, op: Comparison, right: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    if let (Some(first), Some(second)) = (row(left), row(right)) {
        return compared_rows(first, op, second, scope);
    }
    let sides = alike((side(left, scope)?, side(right, scope)?))?;
    compared(left, op, right, sides)
}

/// The values of `(a, b)`.
fn row(expr: &ast::Expr) -> Option<&[ast::Expr]> {
    match expr {
        ast::Expr::Nested(inner) => row(inner),
        ast::Expr::Tuple(values) if !values.is_empty() => Some(values),
        _ => None,
    }
}

/// Rows are equal if all of their values are. Otherwise, the first two that are different decide.
fn compared_rows(left: &[ast::Expr], op: Comparison, right: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    if left.len() != right.len() {
        return unsupported(format!("comparing a row of {} values with one of {}", left.len(), right.len()));
    }
    let is_strictly = match op {
        Comparison::Le => Comparison::Lt,
        Comparison::Ge => Comparison::Gt,
        op => op,
    };
    let mut result = comparison(&left[left.len() - 1], op, &right[right.len() - 1], scope)?;
    for (left, right) in left.iter().zip(right).rev().skip(1) {
        let decides = comparison(left, is_strictly, right, scope)?;
        result = match op {
            Comparison::Eq => decides.and(result),
            Comparison::Ne => decides.or(result),
            _ => decides.or(comparison(left, Comparison::Eq, right, scope)?.and(result)),
        };
    }
    Ok(result)
}

/// `IS NOT DISTINCT FROM`, or `IS DISTINCT FROM`, if it's about `<>`. Null is the same as null there, so the result is never null.
fn distinct(left: &ast::Expr, op: Comparison, right: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let (first, second) = alike((side(left, scope)?, side(right, scope)?))?;
    let is_null = |side: &Side, other: &Side| match (side, other) {
        // Only what it's compared as matters, and nothing in JSON is a value as well.
        (Side::Value(value), Side::Value(other)) if value.ty == Type::Json && !types::is_null(other) => json::compared_with(value.clone(), other.ty).map(Expr::is_null),
        (Side::Value(value), Side::Huge(_)) => Ok(json::as_number(value.clone()).is_null()),
        (Side::Value(value), _) => Ok(value.clone().is_null()),
        _ => Ok(Expr::constant(0, Type::Boolean)),
    };
    let nulls = [is_null(&first, &second)?, is_null(&second, &first)?];
    let compared = compared(left, op, right, (first, second))?;
    let [is_first, is_second] = nulls;
    let [first, second] = [&is_first, &is_second].map(types::constant);
    Ok(match op {
        // One of them is the constant null, so it's only about the other one.
        _ if first == Some(1) || second == Some(1) => {
            let other = if first == Some(1) { is_second } else { is_first };
            if op == Comparison::Eq { other } else { not(other) }
        }
        Comparison::Eq if first == Some(0) || second == Some(0) => certain(compared),
        Comparison::Eq => certain(compared.or(is_first.and(is_second))),
        // If one side can't be null, this is always true or false.
        _ if first == Some(0) => compared.or(is_second),
        _ if second == Some(0) => compared.or(is_first),
        _ => certain(compared.or(Expr::compare(Comparison::Ne, is_first, is_second))),
    })
}

fn compared(left: &ast::Expr, op: Comparison, right: &ast::Expr, sides: (Side, Side)) -> Result<Expr> {
    match sides {
        (Side::Value(left_value), Side::Value(right_value)) => types::compare(op, left_value, right_value).or_else(|error| if is_text_of_json(left) || is_text_of_json(right) {
            unsupported(format!("comparing `{left}` with `{right}`, because `->>` returns text. With `->`, it's converted first, and a cast works as well"))
        } else {
            Err(error)
        }),
        (Side::Value(null), _) | (_, Side::Value(null)) if types::is_null(&null) => Ok(Expr::null(Type::Boolean)),
        (Side::Value(value), Side::Huge(number)) => types::against(op, json::as_number(value), number, 0),
        (Side::Huge(number), Side::Value(value)) => types::against(op.swapped(), json::as_number(value), number, 0),
        (Side::Huge(left), Side::Huge(right)) => Ok(Expr::constant(op.holds(left.cmp(&right) as i64, 0) as i64, Type::Boolean)),
        (Side::Value(value), Side::String(_, text)) if types::is_time(value.ty) => types::compare(op, value.clone(), day_next_to(text, value.ty)?),
        (Side::Value(value), Side::String(expr, text)) if value.ty.is_string() => types::compare(op, value, literal(expr, text)?),
        (Side::String(expr, text), Side::String(other_expr, other)) => types::compare(op, literal(expr, text)?, literal(other_expr, other)?),
        (Side::String(expr, text), Side::Value(value)) if value.ty.is_string() => types::compare(op, literal(expr, text)?, value),
        (Side::String(_, text), Side::Value(value)) if types::is_time(value.ty) => types::compare(op, day_next_to(text, value.ty)?, value),
        (Side::Value(value), Side::String(_, text)) if value.ty.is_float() => types::compare(op, value.clone(), literal_of(text, value.ty)?),
        (Side::String(_, text), Side::Value(value)) if value.ty.is_float() => types::compare(op, literal_of(text, value.ty)?, value),
        _ => unsupported(format!("comparing `{left}` with `{right}`")),
    }
}

/// Whether that's what an expression is right away.
fn is_text_of_json(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Nested(inner) => is_text_of_json(inner),
        _ => matches!(expr, ast::Expr::BinaryOp { op: BinaryOperator::LongArrow, .. }),
    }
}

fn one_of(value: &ast::Expr, list: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    if row(value).is_some() {
        let any = list.iter().map(|other| comparison(value, Comparison::Eq, other, scope)).collect::<Result<Vec<_>>>()?;
        return Ok(any.into_iter().reduce(Expr::or).expect("the list isn't empty"));
    }
    let known = expression(value, scope)?;
    if known.ty == Type::Json {
        return json::one_of(known, list, scope);
    }
    if known.is_composite() || known.ty == intervals::LARGE {
        let same = list.iter().map(|other| comparison(value, Comparison::Eq, other, scope)).collect::<Result<Vec<Expr>>>()?;
        return Ok(same.into_iter().reduce(types::or).expect("the list isn't empty"));
    }
    let (mut constants, mut others) = (vec![], vec![]);
    for expr in list {
        // Next to a moment, the value would have to become one as well.
        let is_known = |value: Expr| types::constant(&value).is_some() && (value.ty.zone().is_none() || known.ty.zone().is_some());
        let is_infinite = string(expr).is_some_and(|text| known.ty.infinity().is_some() && literal_of(text, known.ty).is_ok_and(|value| types::infinite(&value, known.ty).is_some()));
        let is_constant = !is_infinite && (string(expr).is_some() || integer(expr).is_some() || is_known(expression(expr, scope)?) || matches!(known.ty, Type::Blob | Type::Uuid) && blobs::constant(expr, known.ty, scope)?.is_some());
        if is_constant { constants.push(expr) } else { others.push(expr) }
    }
    let mut any = if constants.is_empty() { None } else { Some(one_of_constants(known, &constants, scope)?) };
    for other in others {
        let is_same = comparison(value, Comparison::Eq, other, scope)?;
        any = Some(any.map_or(is_same.clone(), |any| any.or(is_same)));
    }
    Ok(any.expect("the list isn't empty"))
}

pub fn one_of_constants(value: Expr, list: &[&ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    if types::is_null(&value) {
        return Ok(Expr::null(Type::Boolean));
    }
    let value = intervals::key(value);
    if value.ty == Type::Text {
        let text = |expr: &ast::Expr| match string(expr) {
            Some(ast::Value::SingleQuotedString(text)) => Ok(text.as_bytes().into()),
            _ => unsupported(format!("`{expr}` in a list for {}", value.ty)),
        };
        let texts = list.iter().copied().map(text).collect::<Result<Vec<_>>>()?;
        return Ok(types::one_of_texts(value, texts));
    }
    if matches!(value.ty, Type::Blob | Type::Uuid) {
        let bytes = |expr: &ast::Expr| blobs::constant(expr, value.ty, scope)?.map_or_else(|| unsupported(format!("`{expr}` in a list for {}", value.ty)), Ok);
        let all = list.iter().copied().map(bytes).collect::<Result<Vec<_>>>()?;
        return Ok(types::one_of_texts(value, all));
    }
    if let Some(constants) = floats(&value, list, scope)? {
        return types::one_of_floats(value, constants);
    }
    let constant = |expr: &ast::Expr| {
        let not_supported = || unsupported(format!("`{expr}` in a list for {}", value.ty));
        let constant = match side(expr, scope)? {
            Side::String(_, text) if let Some(side) = without_quotes(text, value.ty)? => side,
            side => side,
        };
        let constant = match constant {
            Side::Huge(number) if types::is_exact_number(value.ty) => return Ok(Some((number, 0))),
            Side::String(_, text) if types::is_time(value.ty) => day_next_to(text, value.ty)?,
            // Without a zone, it's a local time.
            Side::Value(constant) if value.ty.zone().is_some() && types::is_moment(constant.ty) => {
                let [constant, _] = zones::alike([constant, value.clone()]);
                constant
            }
            // It's left out if it has more digits than any value.
            Side::Value(constant) if constant.ty.is_time_of_day() && value.ty.is_time_of_day() => {
                let same = types::as_time(constant.clone(), value.ty);
                if types::constant(&types::as_time(same.clone(), constant.ty)) != types::constant(&constant) {
                    return Ok(None);
                }
                same
            }
            Side::Value(constant) => constant,
            _ => return not_supported(),
        };
        if types::infinite(&constant, value.ty).is_some() {
            return not_supported();
        }
        let constant = intervals::key(constant);
        let comparable = constant.ty == value.ty || types::is_exact_number(constant.ty) && types::is_exact_number(value.ty);
        if comparable && let Some(number) = constant.large_constant() {
            return Ok(Some((number, types::scale(constant.ty))));
        }
        match types::constant(&constant) {
            // It's left out if no value can be the same.
            Some(number) if types::is_moment(constant.ty) && types::is_moment(value.ty) => Ok(types::same_moment(number, constant.ty.without_zone(), value.ty.without_zone()).map(|number| (number, 0))),
            Some(_) if comparable && let Some(number) = types::any_constant(&constant) => Ok(Some(number)),
            Some(number) if comparable => Ok(Some((number as i128, types::scale(constant.ty)))),
            _ => not_supported(),
        }
    };
    let constants = list.iter().copied().map(constant).collect::<Result<Vec<_>>>()?;
    types::one_of(value, &constants.into_iter().flatten().collect::<Vec<_>>())
}

/// The constants of a list with numbers, if the value or one of them is a float.
fn floats(value: &Expr, list: &[&ast::Expr], scope: &mut dyn Scope) -> Result<Option<Vec<Expr>>> {
    let mut constants = vec![];
    for expr in list {
        constants.push(match side(expr, scope)? {
            Side::Huge(number) if value.ty.is_float() => types::float(number as f64, value.ty),
            Side::String(_, text) if value.ty.is_float() => literal_of(text, value.ty)?,
            Side::Value(constant) if types::constant(&constant).is_some() && (constant.ty.is_float() || types::is_exact_number(constant.ty)) => constant,
            _ if value.ty.is_float() => return unsupported(format!("`{expr}` in a list for {}", value.ty)),
            _ => return Ok(None),
        });
    }
    let has_floats = value.ty.is_float() || types::is_exact_number(value.ty) && constants.iter().any(|constant| constant.ty.is_float());
    Ok(has_floats.then_some(constants))
}

fn literal(expr: &ast::Expr, value: &ast::Value) -> Result<Expr> {
    match value {
        ast::Value::Boolean(value) => Ok(Expr::constant(*value as i64, Type::Boolean)),
        ast::Value::SingleQuotedString(text) => Ok(Expr::text(text.as_bytes())),
        ast::Value::HexStringLiteral(digits) => blobs::of_digits(digits),
        // It fits everywhere, so its type only matters if there's nothing else.
        ast::Value::Null => Ok(Expr::null(Type::Int32)),
        ast::Value::Number(text, false) => number(text).map_or_else(|| unsupported(format!("`{expr}` as a number with 64 bits")), Ok),
        _ => unsupported(expr),
    }
}

fn number(text: &str) -> Option<Expr> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let digits = whole.trim_start_matches('0').len() + fraction.len();
    // With more digits than a decimal can have, it's a float, as in DuckDB.
    if text.contains(['e', 'E']) || digits > types::MAX_DIGITS as usize {
        return Some(types::float(text.parse().ok()?, Type::Float64));
    }
    if !text.contains('.') {
        let value: i128 = text.parse().ok()?;
        if let Ok(value) = i64::try_from(value) {
            return Some(Expr::constant(value, if i32::try_from(value).is_ok() { Type::Int32 } else { Type::Int64 }));
        }
        if let Ok(value) = u64::try_from(value) {
            return Some(unsigned::known(value));
        }
    }
    let ty = Type::Decimal { digits: (whole.len() + fraction.len()).min(types::MAX_DIGITS as usize) as u8, scale: fraction.len() as u8 };
    Some(Expr::decimal(format!("{whole}{fraction}").parse().ok()?, ty))
}

/// A literal integer of any size, because a constant in a comparison doesn't have to fit in the other
/// side's type.
pub fn integer(expr: &ast::Expr) -> Option<i128> {
    match expr {
        ast::Expr::UnaryOp { op: UnaryOperator::Minus, expr } => Some(-integer(expr)?),
        ast::Expr::Nested(inner) => integer(inner),
        ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::Number(digits, false), .. }) => digits.parse().ok(),
        _ => None,
    }
}

pub fn string(expr: &ast::Expr) -> Option<&ast::Value> {
    match expr {
        ast::Expr::Value(ast::ValueWithSpan { value: value @ ast::Value::SingleQuotedString(_), .. }) => Some(value),
        _ => None,
    }
}

/// A string, also if it's put together from several ones with `||`.
pub fn constant_text(expr: &ast::Expr) -> Option<String> {
    match expr {
        ast::Expr::Nested(inner) => constant_text(inner),
        ast::Expr::BinaryOp { left, op: BinaryOperator::StringConcat, right } => Some(constant_text(left)? + &constant_text(right)?),
        ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::SingleQuotedString(text), .. }) => Some(text.clone()),
        _ => None,
    }
}

/// The value of a string, of any type apart from text.
pub fn literal_of(text: &ast::Value, ty: Type) -> Result<Expr> {
    let ast::Value::SingleQuotedString(text) = text else { return unsupported(format!("`{text}` as a {ty}")) };
    if intervals::is_interval(ty) {
        return intervals::constant(text)?.value();
    }
    if let Some(number) = types::long_decimal(text.as_bytes(), ty) {
        return Ok(number);
    }
    parse_text(text.as_bytes(), ty).map(|value| Expr::constant(value, ty)).ok_or_else(|| Error::NotConverted(cannot_convert(text.as_bytes(), ty)))
}

/// The type for timestamps with nanoseconds, if it's one for microseconds.
fn with_nanos(ty: Type) -> Type {
    ty.zone().map_or(Type::TimestampNs, Type::TimestampTzNs)
}

/// If the type is about days.
fn day_type(ty: &DataType, zone: Zone) -> Option<Type> {
    match ty {
        DataType::Timestamp(None | Some(6), TimezoneInfo::Tz | TimezoneInfo::WithTimeZone) => Some(Type::TimestampTz(zone)),
        DataType::Timestamp(Some(9), TimezoneInfo::Tz | TimezoneInfo::WithTimeZone) => Some(Type::TimestampTzNs(zone)),
        DataType::Custom(name, arguments) if name.to_string().eq_ignore_ascii_case("timestamptz_ns") && arguments.is_empty() => Some(Type::TimestampTzNs(zone)),
        DataType::Date => Some(Type::Date),
        DataType::Timestamp(None | Some(6), TimezoneInfo::None | TimezoneInfo::WithoutTimeZone) | DataType::Datetime(None) => Some(Type::Timestamp),
        DataType::Timestamp(Some(9), TimezoneInfo::None | TimezoneInfo::WithoutTimeZone) => Some(Type::TimestampNs),
        DataType::Custom(name, arguments) if name.to_string().eq_ignore_ascii_case("timestamp_ns") && arguments.is_empty() => Some(Type::TimestampNs),
        _ => None,
    }
}

/// A date or a timestamp next to something with that type, or an interval. If it's too far away for nanoseconds, it can still be compared with them.
fn day_next_to(text: &ast::Value, ty: Type) -> Result<Expr> {
    literal_of(text, ty).or_else(|error| match ty {
        Type::TimestampNs => literal_of(text, Type::Timestamp),
        Type::TimestampTzNs(zone) => literal_of(text, Type::TimestampTz(zone)),
        _ => Err(error),
    })
}

fn sql_type(ty: &DataType, scope: &dyn Scope) -> Result<Type> {
    let context = scope.around().context;
    let ty = type_in(ty, context.zone)?;
    Ok(if ty == intervals::PARTS { context.type_of_intervals() } else { ty })
}

/// The type, in a session with this time zone.
pub fn type_in(ty: &DataType, zone: Zone) -> Result<Type> {
    let decimal = |digits, scale| Type::Decimal { digits, scale };
    match ty {
        DataType::Int(None) | DataType::Integer(None) | DataType::Int4(None) | DataType::Int32 => Ok(Type::Int32),
        DataType::BigInt(None) | DataType::Int8(None) | DataType::Int64 => Ok(Type::Int64),
        // The largest ones need 39 digits, and are an error.
        DataType::HugeInt | DataType::Int128 => Ok(decimal(types::MAX_DIGITS, 0)),
        _ if integers::is_unsigned(ty) => Ok(Type::UInt64),
        _ if let Some(small) = integers::small(ty) => Ok(Type::Small(small)),
        DataType::Boolean | DataType::Bool => Ok(Type::Boolean),
        // As in DuckDB, strings can have any length, even if the type has one.
        DataType::Varchar(_) | DataType::CharacterVarying(_) | DataType::CharVarying(_) | DataType::Char(_) | DataType::Character(_) => Ok(Type::Text),
        DataType::Text | DataType::String(_) => Ok(Type::Text),
        DataType::Blob(None) | DataType::Bytea | DataType::Binary(None) | DataType::Varbinary(None) | DataType::Bytes(None) => Ok(Type::Blob),
        DataType::Uuid => Ok(Type::Uuid),
        DataType::JSON => Ok(Type::Json),
        DataType::JSONB => Err(Error::NoJsonb),
        DataType::Interval { fields: None, precision: None } => Ok(intervals::PARTS),
        DataType::Time(None | Some(6), TimezoneInfo::None | TimezoneInfo::WithoutTimeZone) => Ok(Type::Time),
        DataType::Time(Some(9), TimezoneInfo::None | TimezoneInfo::WithoutTimeZone) => Ok(Type::TimeNs),
        DataType::Custom(name, arguments) if name.to_string().eq_ignore_ascii_case("time_ns") && arguments.is_empty() => Ok(Type::TimeNs),
        DataType::Time(_, TimezoneInfo::Tz | TimezoneInfo::WithTimeZone) => unsupported(format!("{ty}, because without a date, an offset doesn't say what the local time is elsewhere. There's `TIME` without one")),
        DataType::Float(ExactNumberInfo::None) | DataType::Real | DataType::Float4 => Ok(Type::Float32),
        DataType::Double(ExactNumberInfo::None) | DataType::DoublePrecision | DataType::Float8 => Ok(Type::Float64),
        _ if let Some(day) = day_type(ty, zone) => Ok(day),
        DataType::Struct(fields, _) => {
            let field = |field: &ast::StructField| match (&field.field_name, &field.options) {
                (Some(name), None) => Ok((name.value.clone(), type_in(&field.field_type, zone)?)),
                _ => unsupported(format!("the type {ty}, because its fields need names")),
            };
            let fields = fields.iter().map(field).collect::<Result<Vec<_>>>()?;
            if fields.is_empty() { unsupported("a struct without any fields") } else { Ok(Type::with_fields(fields)) }
        }
        DataType::Map(key, value, _) => Ok(Type::map(type_in(key, zone)?, type_in(value, zone)?)),
        DataType::Array(ast::ArrayElemTypeDef::SquareBracket(of, None) | ast::ArrayElemTypeDef::Qualified(of, None)) => type_in(of, zone).map(Type::list),
        DataType::Array(ast::ArrayElemTypeDef::SquareBracket(of, Some(len)) | ast::ArrayElemTypeDef::Qualified(of, Some(len))) => arrays::with_length(type_in(of, zone)?, *len, ty),
        _ if let Some(vector) = arrays::vector(ty) => vector,
        DataType::Decimal(info) | DataType::Numeric(info) => match *info {
            ExactNumberInfo::None => Ok(decimal(18, 3)),
            ExactNumberInfo::Precision(digits @ 1..=38) => Ok(decimal(digits as u8, 0)),
            ExactNumberInfo::PrecisionAndScale(digits @ 1..=38, scale) if (0..=digits as i64).contains(&scale) => {
                Ok(decimal(digits as u8, scale as u8))
            }
            _ => unsupported(format!("the type {ty}")),
        },
        _ => unsupported(format!("the type {ty}")),
    }
}

/// If an aggregate with this name is about how far values are from their average.
fn spread(name: &str) -> Option<Spread> {
    Some(match name {
        "stddev" | "stddev_samp" => Spread::Variance { of_sample: true, is_root: true },
        "stddev_pop" => Spread::Variance { of_sample: false, is_root: true },
        "variance" | "var_samp" => Spread::Variance { of_sample: true, is_root: false },
        "var_pop" => Spread::Variance { of_sample: false, is_root: false },
        "skewness" => Spread::Skewness,
        "kurtosis" => Spread::Kurtosis { of_sample: true },
        "kurtosis_pop" => Spread::Kurtosis { of_sample: false },
        _ => return None,
    })
}

/// Whether an aggregate is 0 and not null if there are no values.
pub fn is_count(function: &ast::Function) -> bool {
    ["count", "count_if", "countif", "regr_count", "approx_count_distinct", "approx_distinct", summary::ROUGH_COUNT, "entropy"].contains(&&function.name.to_string().to_lowercase()[..])
}

/// Not if it's a window function, which has a value for each row.
pub fn is_aggregate(function: &ast::Function) -> bool {
    let name = function.name.to_string().to_lowercase();
    let is_known = ["sum", "avg", "min", "max", "string_agg", "array_agg", "list", "json_group_array", "json_agg", "json_group_object", "json_object_agg", "bool_and", "every", "bool_or", "bit_and", "bit_or", "bit_xor", "product"].contains(&&name[..]);
    function.over.is_none() && (is_known || is_count(function) || spread(&name).is_some() || Which::of(&name).is_some() || quantiles::Which::of(&name).is_some() || pairs::Which::of(&name).is_some() || counts::Which::of(&name).is_some())
}

/// What an aggregate is calculated from.
pub struct Aggregates {
    /// Most need a single one, but a quantile can be between two values.
    pub parts: Vec<Aggregate>,
    result: ResultOf,
    /// The type that the value has, if that's [smaller](Type::Small).
    small: Option<Type>,
    /// If it's a list, how many of its first values are needed.
    needed: Option<usize>,
}

/// How to get from the columns of the parts to the value.
enum ResultOf {
    Itself,
    /// It's a text with these bytes.
    Bytes,
    /// It's a float, but stands for a value of this type.
    AverageOf(Type),
    /// The parts are the sums of the months, days and microseconds of an interval, and maybe how many there were.
    Interval { is_average: bool, is_large: bool },
    /// The parts are the sum of the numbers that are stored for a `UBIGINT`, and how many there were.
    Stored { is_average: bool },
    Quantiles(Quantiles),
    Struct(Parts),
    Correlation,
    /// The parts are the different values of this type, and how often each of them comes. It's a map with both, or a list with those that come most often.
    Counts { of: Type, first: Option<usize> },
    /// The parts are the sum of [the logarithms](OfCounts::Logarithms), and how many values there are.
    Entropy,
    /// It's `-1 - value`, which has the opposite bits.
    OppositeBits,
    /// It's all 64 bits of a `UBIGINT`, or the opposite ones.
    UnsignedBits { are_opposite: bool },
    /// It's a [key](lists::sort_key_with_list) for a list with values of this type.
    SortKey(Type),
    /// The same for what was [collected](lists::as_collected) for a list. If these are structs, there's a part for each of their columns.
    Items(Type),
    /// The values are [packed](structs::packed) structs of this type.
    PackedItems(Type),
    /// Everything between the brackets of an array or an object in JSON.
    Json { is_object: bool },
}

impl Aggregates {
    fn new(parts: Vec<Aggregate>) -> Aggregates {
        Aggregates::with(parts, ResultOf::Itself)
    }

    fn with(parts: Vec<Aggregate>, result: ResultOf) -> Aggregates {
        Aggregates { parts, result, small: None, needed: None }
    }

    /// Something of the best row, which can be a struct.
    fn of_best((best, parts): (Vec<BestRow>, Parts)) -> Aggregates {
        Aggregates::with(best.into_iter().map(|best| Aggregate::Best(Box::new(best))).collect(), ResultOf::Struct(parts))
    }

    /// The same if only the first values of the list are needed.
    fn first(self, count: usize) -> Aggregates {
        let first = |part: Aggregate| {
            let (part, is_distinct) = if let Aggregate::Distinct(part) = part { (*part, true) } else { (part, false) };
            let Aggregate::Concat(of) = part else { unreachable!("it isn't a list") };
            Aggregate::Concat(Box::new(TextOfRows { needed: Some(count), is_distinct: of.is_distinct || is_distinct, ..*of }))
        };
        Aggregates { parts: self.parts.into_iter().map(first).collect(), needed: Some(count), ..self }
    }

    /// Its value, given the columns with those of its parts.
    pub fn value(&self, columns: impl Iterator<Item = Expr>) -> Expr {
        let value = self.whole_value(columns);
        if let Some(count) = self.needed { lists::first(value, count) } else { value }
    }

    fn whole_value(&self, mut columns: impl Iterator<Item = Expr>) -> Expr {
        if let ResultOf::Quantiles(quantiles) = &self.result {
            return quantiles.value(columns);
        }
        if let ResultOf::Interval { is_average, is_large } = self.result {
            return intervals::of_sums(columns, is_average, is_large);
        }
        if let ResultOf::Struct(parts) = self.result {
            return parts.value(&mut columns);
        }
        if let ResultOf::Items(of) = self.result {
            return Expr::each_stored(Type::list(of), &mut |ty| lists::of_items(columns.next().expect("there's one for each part"), lists::values_of(ty).expect("it's a list")));
        }
        let value = columns.next().expect("there is one");
        let value = match self.result {
            ResultOf::Itself | ResultOf::Quantiles(_) | ResultOf::Interval { .. } | ResultOf::Struct(_) | ResultOf::Items(_) => value,
            ResultOf::Counts { of, first } => counts::value(lists::of_items(value, of), lists::of_items(columns.next().expect("there are two"), Type::Int64), first),
            ResultOf::Bytes => value.as_text(Type::Blob),
            ResultOf::Entropy => counts::entropy(value, columns.next().expect("there are two")),
            ResultOf::Stored { is_average } => unsigned::of_sum(value, columns.next().expect("there are two"), is_average),
            ResultOf::AverageOf(ty) => types::converted_float(value, ty),
            ResultOf::Correlation => pairs::limited(value),
            ResultOf::OppositeBits => opposite_bits(value),
            ResultOf::UnsignedBits { are_opposite } => unsigned::of_bits(if are_opposite { opposite_bits(value) } else { value }),
            ResultOf::SortKey(of) => lists::of_sort_key(value, of),
            ResultOf::PackedItems(of) => lists::each_value(lists::of_items(value, Type::Text), of, &|packed| Ok(structs::unpacked(packed, of))).expect("it's always possible"),
            ResultOf::Json { is_object } => making_json::of_rows(value, is_object),
        };
        if let Some(small) = self.small { value.with_small(small) } else { value }
    }
}

/// Whether it says which keys of a group are missing.
pub fn is_grouping(function: &ast::Function) -> bool {
    let name = function.name.to_string();
    ["grouping", "grouping_id"].into_iter().any(|other| name.eq_ignore_ascii_case(other))
}

pub fn aggregates(expr: &ast::Expr, function: &ast::Function, scope: &mut dyn Scope) -> Result<Aggregates> {
    let FunctionArguments::List(list) = &function.args else { return unsupported(expr) };
    let name = function.name.to_string().to_lowercase();
    // The order of the rows makes no difference for all others.
    if !list.clauses.is_empty() && !is_joined(&name) && Which::of(&name).is_none() && quantiles::Which::of(&name).is_none() {
        let mut keys = list.clauses.iter().flat_map(|clause| if let ast::FunctionArgumentClause::OrderBy(keys) = clause { &keys[..] } else { &[] });
        keys.try_for_each(|key| expression(&key.expr, scope).map(|_| ()))?;
        let clauses: Vec<_> = list.clauses.iter().filter(|clause| !matches!(clause, ast::FunctionArgumentClause::OrderBy(_))).cloned().collect();
        if clauses.len() < list.clauses.len() {
            let list = ast::FunctionArgumentList { clauses, ..list.clone() };
            let function = ast::Function { args: FunctionArguments::List(list), ..function.clone() };
            return aggregates(&ast::Expr::Function(function.clone()), &function, scope);
        }
    }
    if let Some((ast::FunctionArgumentClause::Limit(count), others)) = list.clauses.split_last() && Joins::named(&name) == Some(Joins::Values) {
        // As in DuckDB for `max(x, 3)`.
        let Some(count @ 1..1_000_000) = integer(count) else {
            return unsupported(format!("`{expr}`, because the number of values has to be a constant from 1 to 999,999"));
        };
        let list = ast::FunctionArgumentList { clauses: others.to_vec(), ..list.clone() };
        let function = ast::Function { args: FunctionArguments::List(list), ..function.clone() };
        return Ok(aggregates(&ast::Expr::Function(function.clone()), &function, scope)?.first(count as usize));
    }
    if let Some(result) = Joins::named(&name) {
        let (texts, result) = text_of_rows(expr, function, list, result, scope)?;
        let aggregate = |of: TextOfRows| {
            // In a list, different values can have any order, unless there's one in the query. Texts come in the order of the table.
            let is_any_order = matches!(result, ResultOf::Items(_) | ResultOf::PackedItems(_)) && of.is_distinct && of.order.is_empty();
            if is_any_order { Aggregate::Distinct(Box::new(Aggregate::Concat(Box::new(TextOfRows { is_distinct: false, ..of })))) } else { Aggregate::Concat(Box::new(of)) }
        };
        return Ok(Aggregates::with(texts.into_iter().map(aggregate).collect(), result));
    }
    if let Some(which) = Which::of(&name) {
        return best_rows::value(expr, function, list, which, scope).map(Aggregates::of_best);
    }
    if let Some(which) = quantiles::Which::of(&name) {
        return quantiles::aggregates(expr, function, list, which, scope).map(|(parts, quantiles)| Aggregates::with(parts, ResultOf::Quantiles(quantiles)));
    }
    if let Some(which) = counts::Which::of(&name) {
        let (parts, of) = counts::aggregates(expr, function, list, which, scope)?;
        return Ok(Aggregates::with(parts, if which == counts::Which::Entropy { ResultOf::Entropy } else { ResultOf::Counts { of: of.0, first: of.1 } }));
    }
    if let Some(which) = pairs::Which::of(&name) {
        let result = if which.is_correlation() { ResultOf::Correlation } else { ResultOf::Itself };
        return pairs::aggregate(expr, function, list, which, scope).map(|aggregate| Aggregates::with(vec![aggregate], result));
    }
    let [FunctionArg::Unnamed(argument)] = &list.args[..] else { return unsupported(expr) };
    let (name, is_distinct) = (function.name.to_string(), list.duplicate_treatment == Some(ast::DuplicateTreatment::Distinct));
    let filter = function.filter.as_ref().map_or(String::new(), |filter| format!(" FILTER (WHERE {filter})"));
    // This also rules out an order and so on.
    if expr.to_string() != format!("{name}({}{argument}){filter}", if is_distinct { "DISTINCT " } else { "" }) {
        return unsupported(expr);
    }
    let name = name.to_lowercase();
    let filter = function.filter.as_ref().map(|filter| passes(filter, scope)).transpose()?;
    let filtered = |value: Expr| only_if(filter.as_ref(), value);
    let value = match argument {
        FunctionArgExpr::Wildcard if name == "count" && !is_distinct => {
            let row = Expr::constant(1, Type::Int32);
            return Ok(Aggregates::new(vec![if filter.is_some() { Aggregate::Count(filtered(row)) } else { Aggregate::CountRows }]));
        }
        FunctionArgExpr::Expr(condition) if ["count_if", "countif"].contains(&&name[..]) && !is_distinct => {
            let row = Expr::case_if_needed(passes(condition, scope)?, Expr::constant(1, Type::Int32), Expr::null(Type::Int32));
            return Ok(Aggregates::new(vec![Aggregate::Count(filtered(row))]));
        }
        FunctionArgExpr::Expr(condition) if ["bool_and", "every", "bool_or"].contains(&&name[..]) => {
            // False comes before true.
            let value = filtered(predicate(condition, scope)?);
            return Ok(Aggregates::new(vec![if name == "bool_or" { Aggregate::Max(value) } else { Aggregate::Min(value) }]));
        }
        FunctionArgExpr::Expr(value) => exact(value, scope).map(filtered),
        _ => return unsupported(expr),
    };
    // Those that return one of the values, or some of their bits, do that with the same type.
    let ty = value.as_ref().ok().map(|value| value.ty);
    let small = ty.filter(|ty| *ty != ty.without_small() && !ty.without_small().is_composite());
    let value = value.map(Expr::without_small);
    if is_distinct && ["sum", "avg"].contains(&&name[..]) && value.as_ref().is_ok_and(|value| value.ty == Type::UInt64) {
        // Finding the different ones is about what's stored.
        let value = value?;
        let parts = [Aggregate::Sum(unsigned::as_decimal(value.clone())), Aggregate::Count(value)].map(|part| Aggregate::Distinct(Box::new(part)));
        return Ok(Aggregates::with(parts.into(), ResultOf::Stored { is_average: name == "avg" }));
    }
    let of_numbers = |aggregate: &dyn Fn(Expr) -> Aggregate, value: Expr, others: &[Type]| {
        // Sums are exact, and all others are about floats anyway.
        let value = match value.ty {
            Type::UInt64 if ["sum", "avg"].contains(&&name[..]) => unsigned::signed(value),
            Type::UInt64 => types::converted_float(value, Type::Float64),
            _ => value,
        };
        let is_possible = types::is_number(value.ty) || others.contains(&value.ty) || intervals::is_interval(value.ty) && ["sum", "avg"].contains(&&name[..]);
        if value.ty.is_float() {
            // Their sums have 64 bits, also for smaller ones.
            types::cast(value, Type::Float64).map(aggregate)
        } else if is_possible { Ok(aggregate(value)) } else { unsupported(format!("`{expr}`, because it's of {}", value.ty)) }
    };
    // The average is a float at first.
    let mut average_of = None;
    let aggregate = match &name[..] {
        "count" if is_distinct => {
            let mut value = value?;
            if value.is_composite() {
                value = structs::packed(value)?;
            }
            intervals::check_key(value.ty)?;
            Aggregate::Count(intervals::sortable(value))
        }
        // The first column says whether a struct is there.
        "count" => Aggregate::Count(value?.stored().swap_remove(0)),
        "approx_count_distinct" | "approx_distinct" | summary::ROUGH_COUNT => {
            let (mut value, _) = Parts::of(value?, true)?;
            let precision = if name == summary::ROUGH_COUNT { Precision::Rough } else { Precision::Approximate };
            return Ok(Aggregates::new(vec![Aggregate::ApproximateCount { of: intervals::sortable(value.remove(0)), precision }]));
        }
        "sum" | "avg" if let Ok(value) = &value && intervals::has_parts(value.ty) => {
            if is_distinct {
                return unsupported(format!("`{expr}`, because intervals of the same length can look different"));
            }
            let parts = intervals::Interval::of(value.clone()).null_together();
            let is_average = name == "avg";
            let count = is_average.then(|| Aggregate::Count(parts.micros.clone()));
            let sums = [parts.months, parts.days, parts.micros].map(Aggregate::Sum);
            return Ok(Aggregates::with(sums.into_iter().chain(count).collect(), ResultOf::Interval { is_average, is_large: value.ty == intervals::LARGE }));
        }
        "product" => of_numbers(&|of| Aggregate::Product(if of.ty.is_float() { of } else { of.convert(Type::Float64) }), value?, &[])?,
        "bit_and" | "bit_or" | "bit_xor" => {
            let value = value?;
            let is_unsigned = value.ty == Type::UInt64;
            let value = if is_unsigned { unsigned::bits(value) } else { value };
            if !matches!(value.ty, Type::Int32 | Type::Int64) {
                return unsupported(format!("`{expr}`, because it's of {}", value.ty));
            }
            // A bit is in all of them if none has the opposite one.
            let (value, result) = if name == "bit_and" { (opposite_bits(value), ResultOf::OppositeBits) } else { (value, ResultOf::Itself) };
            let result = if is_unsigned { ResultOf::UnsignedBits { are_opposite: name == "bit_and" } } else { result };
            let aggregate = Aggregate::Bits { of: value, is_xor: name == "bit_xor" };
            // For the others, it makes no difference how often a value comes.
            let parts = vec![if is_distinct && name == "bit_xor" { Aggregate::Distinct(Box::new(aggregate)) } else { aggregate }];
            return Ok(Aggregates { small, ..Aggregates::with(parts, result) });
        }
        "sum" => of_numbers(&Aggregate::Sum, value?, &[Type::Boolean])?,
        "avg" => {
            let value = value?;
            average_of = Some(value.ty).filter(|ty| matches!(ty, Type::Time | Type::TimeNs | Type::Interval(_)));
            of_numbers(&Aggregate::Average, value, &[Type::Time, Type::TimeNs])?
        }
        name if let Some(kind) = spread(name) => of_numbers(&|of| Aggregate::Spread { of, kind }, value?, &[])?,
        // Which values come more than once doesn't matter for these.
        "min" | "max" => {
            let mut value = value?;
            let mut result = ResultOf::Itself;
            if value.is_composite() {
                return best_rows::extreme(value.with_small(ty.expect("there's a value")), name == "max", filter.as_ref()).map(Aggregates::of_best);
            }
            intervals::check_key(value.ty)?;
            if let Some(of) = lists::values_of(value.ty) {
                (value, result) = (lists::sort_key_with_list(value), ResultOf::SortKey(of));
            }
            let part = if name == "min" { Aggregate::Min(value) } else { Aggregate::Max(value) };
            return Ok(Aggregates { small, ..Aggregates::with(vec![part], result) });
        }
        _ => return unsupported(expr),
    };
    let aggregates = Aggregates::new(vec![if is_distinct { Aggregate::Distinct(Box::new(aggregate)) } else { aggregate }]);
    Ok(match average_of {
        Some(ty) => Aggregates { result: ResultOf::AverageOf(ty), ..aggregates },
        None => aggregates,
    })
}

/// `-1 - value`, which always fits.
fn opposite_bits(value: Expr) -> Expr {
    let ty = value.ty;
    Expr::arithmetic(Arithmetic::Subtract, Expr::constant(-1, ty), value, ty)
}

/// The value of an aggregate if the row passes its filter. No aggregate counts nulls, so these can take the place of what's left out.
pub fn only_if(filter: Option<&Expr>, value: Expr) -> Expr {
    let ty = value.ty;
    match filter {
        Some(filter) => Expr::case_if_needed(filter.clone(), value, Expr::null(ty)),
        None => value,
    }
}

/// Whether an aggregate has a `DISTINCT`, and its `ORDER BY`. Apart from these and a filter, there can only be arguments without names.
pub fn distinct_and_order<'a>(expr: &ast::Expr, function: &ast::Function, list: &'a ast::FunctionArgumentList) -> Result<(bool, &'a [ast::OrderByExpr])> {
    let is_distinct = list.duplicate_treatment == Some(ast::DuplicateTreatment::Distinct);
    let keys = match &list.clauses[..] {
        [] => &[][..],
        [ast::FunctionArgumentClause::OrderBy(keys)] => keys,
        _ => return unsupported(expr),
    };
    // Nothing else can be there.
    let distinct = if is_distinct { "DISTINCT " } else { "" };
    let order: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
    let order = if keys.is_empty() { String::new() } else { format!(" ORDER BY {}", order.join(", ")) };
    let filter = function.filter.as_ref().map_or(String::new(), |filter| format!(" FILTER (WHERE {filter})"));
    let arguments: Vec<String> = list.args.iter().map(|argument| argument.to_string()).collect();
    if expr.to_string() != format!("{}({distinct}{}{order}){filter}", function.name, arguments.join(", ")) {
        return unsupported(expr);
    }
    Ok((is_distinct, keys))
}

/// The aggregates that put a text together from all rows.
#[derive(Clone, Copy, PartialEq)]
enum Joins {
    /// `string_agg(value, separator)`
    Texts,
    /// `array_agg(value)`. Its texts have the values in them, and nulls count as well.
    Values,
    /// `json_group_array(value)` and `json_group_object(key, value)`, where nulls also count.
    Json,
    JsonWithKeys,
}

impl Joins {
    fn named(name: &str) -> Option<Joins> {
        Some(match name {
            "string_agg" => Joins::Texts,
            "array_agg" | "list" => Joins::Values,
            "json_group_array" | "json_agg" => Joins::Json,
            "json_group_object" | "json_object_agg" => Joins::JsonWithKeys,
            _ => return None,
        })
    }
}

/// Whether an aggregate with this name puts all of its values together.
pub fn is_joined(name: &str) -> bool {
    Joins::named(name).is_some()
}

/// The texts for these, also with `DISTINCT` and `ORDER BY`. For a list of structs, there are several, and all of them have the same order.
fn text_of_rows(expr: &ast::Expr, function: &ast::Function, list: &ast::FunctionArgumentList, joins: Joins, scope: &mut dyn Scope) -> Result<(Vec<TextOfRows>, ResultOf)> {
    let (value, other) = match (&list.args[..], joins) {
        ([FunctionArg::Unnamed(FunctionArgExpr::Expr(value))], Joins::Values | Joins::Json) => (value, None),
        ([FunctionArg::Unnamed(FunctionArgExpr::Expr(value)), FunctionArg::Unnamed(FunctionArgExpr::Expr(other))], Joins::Texts | Joins::JsonWithKeys) => (value, Some(other)),
        (_, Joins::Texts) => return unsupported(format!("`{expr}`, because it needs a value and a separator")),
        (_, Joins::JsonWithKeys) => return unsupported(format!("`{expr}`, because it needs a key and a value")),
        _ => return unsupported(format!("`{expr}`, because it needs a single value")),
    };
    let (is_distinct, keys) = distinct_and_order(expr, function, list)?;
    let has_json = matches!(joins, Joins::Json | Joins::JsonWithKeys);
    let value = if has_json { making_json::value(value, scope)? } else { exact(value, scope)? };
    let ty = value.ty;
    let mut value = value.without_small();
    if is_distinct && intervals::has_parts(value.ty) {
        return unsupported(format!("`{expr}`, because intervals of the same length can look different"));
    }
    if joins == Joins::Values {
        structs::check(value.ty)?;
    }
    let mut more = vec![];
    let (text, separator, result) = match (joins, other) {
        (Joins::Texts, Some(separator)) => {
            let separator = match text(expr, separator, scope).or_else(|error| if value.ty == Type::Blob { blobs::expected(expr, separator, scope) } else { Err(error) })?.kind {
                ExprKind::Text(separator) => separator,
                ExprKind::Null => ConstantText::new(b""),
                _ => return unsupported(format!("`{expr}`, because the separator isn't a constant")),
            };
            match value.ty {
                Type::Blob => (value.clone().as_text(Type::Text), separator, ResultOf::Bytes),
                _ => (types::cast(value.clone(), Type::Text)?, separator, ResultOf::Itself),
            }
        }
        (Joins::JsonWithKeys, Some(other)) => (making_json::member(value.clone(), making_json::value(other, scope)?)?, ConstantText::new(b","), ResultOf::Json { is_object: true }),
        (Joins::Json, _) => (making_json::part(value.clone())?, ConstantText::new(b","), ResultOf::Json { is_object: false }),
        _ if value.is_composite() && is_distinct => {
            value = structs::packed(value)?;
            (lists::as_collected(value.clone()), ConstantText::new(b""), ResultOf::PackedItems(ty))
        }
        _ if value.is_composite() => {
            let mut columns = value.clone().stored().into_iter().map(lists::as_collected);
            let first = columns.next().expect("that's whether it's there");
            more.extend(columns);
            (first, ConstantText::new(b""), ResultOf::Items(ty))
        }
        _ => (lists::as_collected(value.clone()), ConstantText::new(b""), ResultOf::Items(ty)),
    };
    let filter = function.filter.as_ref().map(|filter| passes(filter, scope)).transpose()?;
    let texts = [text].into_iter().chain(more).map(|text| only_if(filter.as_ref(), text));
    let value = if value.is_composite() { value } else { lists::in_order(value) };
    let mut order: Vec<SortKey> = vec![];
    for ast::OrderByExpr { expr: key, options, .. } in keys {
        for key in sort_keys(expression(key, scope)?, options)? {
            // A text that comes more than once could have several places otherwise.
            if is_distinct && key.expr.in_terms_of(std::slice::from_ref(&value)).is_none() {
                return unsupported(format!("`{expr}`, because each text only counts once, so the order can only depend on that text"));
            }
            if !key.expr.columns().is_empty() && order.iter().all(|other| other.expr != key.expr) {
                order.push(key);
            }
        }
    }
    Ok((texts.map(|text| TextOfRows { text, separator: separator.clone(), is_distinct, order: order.clone(), needed: None, is_of_join: false }).collect(), result))
}
