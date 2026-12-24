//! Turns expressions in SQL into typed ones.

use super::{Output, dates, types, unsupported};
use crate::{Aggregate, Arithmetic, Comparison, Error, Expr, ExprKind, Pattern, Result, Schema, TextFunction, Type};
use sqlparser::ast::{
    self, BinaryOperator, CastKind, DataType, ExactNumberInfo, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, InTarget, UnaryOperator,
};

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
        Ok(columns.map(|(i, c)| Output { expr: Expr::column(i, c.ty), name: c.name.clone() }).collect())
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
        if let ast::Expr::Function(function) = expr
            && is_aggregate(function)
        {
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

/// Names can also be those of columns in the result, which are mostly aliases.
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
        let is_named = |output: &&Output| output.name.eq_ignore_ascii_case(&name.value);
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
        ast::Expr::Value(value) => literal(expr, &value.value),
        ast::Expr::TypedString(string) if string.data_type == DataType::Date => date(expr, &string.value.value),
        ast::Expr::UnaryOp { op, expr: inner } => match op {
            UnaryOperator::Plus => expression(inner, scope),
            UnaryOperator::Minus => types::negative(expression(inner, scope)?),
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
        ast::Expr::Like { negated, any: false, expr: value, pattern, escape_char } => {
            let matches = like(expr, value, pattern, escape_char.as_deref(), false, scope)?;
            Ok(if *negated { not(matches) } else { matches })
        }
        ast::Expr::ILike { negated, any: false, expr: value, pattern, escape_char } => {
            let matches = like(expr, value, pattern, escape_char.as_deref(), true, scope)?;
            Ok(if *negated { not(matches) } else { matches })
        }
        ast::Expr::Function(function) => text_function(expr, function, scope),
        ast::Expr::IsNull(value) => Ok(expression(value, scope)?.is_null()),
        ast::Expr::IsNotNull(value) => Ok(not(expression(value, scope)?.is_null())),
        ast::Expr::Cast { kind: CastKind::Cast | CastKind::DoubleColon, expr: value, data_type, format: None } => {
            if let (Some(value), DataType::Date) = (string(value), data_type) {
                return date(expr, value);
            }
            let ty = sql_type(data_type)?;
            match string(value) {
                Some(text) if ty.is_float() => float(expr, text, ty),
                _ => types::cast(expression(value, scope)?, ty),
            }
        }
        _ => unsupported(expr),
    }
}

fn binary(expr: &ast::Expr, left: &ast::Expr, op: &BinaryOperator, right: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let mut arithmetic = |op| match (left, right) {
        (date, ast::Expr::Interval(interval)) if matches!(op, Arithmetic::Add | Arithmetic::Subtract) => moved(expr, expression(date, scope)?, interval, op),
        (ast::Expr::Interval(interval), date) if op == Arithmetic::Add => moved(expr, expression(date, scope)?, interval, op),
        _ => types::arithmetic(op, expression(left, scope)?, expression(right, scope)?),
    };
    let op = match op {
        BinaryOperator::Plus => return arithmetic(Arithmetic::Add),
        BinaryOperator::Minus => return arithmetic(Arithmetic::Subtract),
        BinaryOperator::Multiply => return arithmetic(Arithmetic::Multiply),
        BinaryOperator::DuckIntegerDivide => return arithmetic(Arithmetic::Divide),
        BinaryOperator::Modulo => return arithmetic(Arithmetic::Remainder),
        BinaryOperator::Divide => return types::quotient(expression(left, scope)?, expression(right, scope)?),
        BinaryOperator::And => return Ok(types::and(predicate(left, scope)?, predicate(right, scope)?)),
        BinaryOperator::Or => return Ok(predicate(left, scope)?.or(predicate(right, scope)?)),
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
        _ => return unsupported(expr),
    };
    comparison(left, op, right, scope)
}

fn like(expr: &ast::Expr, value: &ast::Expr, pattern: &ast::Expr, escape: Option<&ast::Expr>, ignores_case: bool, scope: &mut dyn Scope) -> Result<Expr> {
    let value = expression(value, scope)?;
    let Some(ast::Value::SingleQuotedString(pattern)) = string(pattern).filter(|_| value.ty == Type::Text) else { return unsupported(expr) };
    let escape = match escape {
        None => Some('\\'),
        Some(escape) => {
            let Some(ast::Value::SingleQuotedString(escape)) = string(escape) else { return unsupported(expr) };
            let mut chars = escape.chars();
            let first = chars.next();
            let before = pattern.chars().rev().take_while(|char| Some(*char) == first).count();
            // At the end of the pattern, there's nothing that it could be about.
            if chars.next().is_some() || before % 2 == 1 {
                return unsupported(expr);
            }
            first
        }
    };
    Ok(types::like(value, Pattern::new(pattern, escape, ignores_case)))
}

/// The number of characters in a text, or of bytes.
fn text_function(expr: &ast::Expr, function: &ast::Function, scope: &mut dyn Scope) -> Result<Expr> {
    let name = function.name.to_string();
    let result = match &name.to_lowercase()[..] {
        "length" | "len" | "char_length" | "character_length" => TextFunction::Characters,
        "strlen" => TextFunction::Length,
        _ => return unsupported(expr),
    };
    let FunctionArguments::List(list) = &function.args else { return unsupported(expr) };
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(argument))] = &list.args[..] else { return unsupported(expr) };
    let value = expression(argument, scope)?;
    // Nothing else may be in there, as for aggregates.
    if value.ty != Type::Text || expr.to_string() != format!("{name}({argument})") {
        return unsupported(expr);
    }
    Ok(Expr::of_text(result, value))
}

/// An expression that is true or false.
pub fn predicate(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let predicate = expression(expr, scope)?;
    if predicate.ty == Type::Boolean { Ok(predicate) } else { unsupported(format!("`{expr}` as a condition")) }
}

fn not(predicate: Expr) -> Expr {
    match predicate.kind {
        ExprKind::Compare { op, left, right } => Expr::compare(op.negated(), *left, *right),
        ExprKind::Not(inner) => *inner,
        _ => predicate.negated(),
    }
}

/// One side of a comparison, where a few more things are allowed than elsewhere.
enum Side<'a> {
    Value(Expr),
    /// An integer with more than 64 bits.
    Huge(i128),
    /// A string, which becomes a date if it's compared with one.
    String(&'a ast::Expr, &'a ast::Value),
}

fn side<'a>(expr: &'a ast::Expr, scope: &mut dyn Scope) -> Result<Side<'a>> {
    if let Some(value) = string(expr) {
        return Ok(Side::String(expr, value));
    }
    if let Some(number) = integer(expr).filter(|number| i64::try_from(number.abs()).is_err()) {
        return Ok(Side::Huge(number));
    }
    expression(expr, scope).map(Side::Value)
}

fn comparison(left: &ast::Expr, op: Comparison, right: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    match (side(left, scope)?, side(right, scope)?) {
        (Side::Value(left), Side::Value(right)) => types::compare(op, left, right),
        (Side::Value(value), Side::Huge(number)) => types::against(op, value, number, 0),
        (Side::Huge(number), Side::Value(value)) => types::against(op.swapped(), value, number, 0),
        (Side::Value(value), Side::String(expr, text)) if value.ty == Type::Date => types::compare(op, value, date(expr, text)?),
        (Side::Value(value), Side::String(_, ast::Value::SingleQuotedString(text))) if value.ty == Type::Text => types::against_text(op, value, text),
        (Side::String(_, ast::Value::SingleQuotedString(text)), Side::Value(value)) if value.ty == Type::Text => {
            types::against_text(op.swapped(), value, text)
        }
        (Side::String(expr, text), Side::Value(value)) if value.ty == Type::Date => types::compare(op, date(expr, text)?, value),
        (Side::Value(value), Side::String(expr, text)) if value.ty.is_float() => types::compare(op, value.clone(), float(expr, text, value.ty)?),
        (Side::String(expr, text), Side::Value(value)) if value.ty.is_float() => types::compare(op, float(expr, text, value.ty)?, value),
        _ => unsupported(format!("comparing `{left}` with `{right}`")),
    }
}

fn one_of(value: &ast::Expr, list: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    let value = expression(value, scope)?;
    if value.ty == Type::Text {
        let text = |expr: &ast::Expr| match string(expr) {
            Some(ast::Value::SingleQuotedString(text)) => Ok(text.as_bytes().into()),
            _ => unsupported(format!("`{expr}` in a list for {}", value.ty)),
        };
        let texts = list.iter().map(text).collect::<Result<Vec<_>>>()?;
        return Ok(types::one_of_texts(value, texts));
    }
    if let Some(constants) = floats(&value, list, scope)? {
        return types::one_of_floats(value, constants);
    }
    let constant = |expr: &ast::Expr| {
        let not_supported = || unsupported(format!("`{expr}` in a list for {}", value.ty));
        let constant = match side(expr, scope)? {
            Side::Huge(number) if types::is_number(value.ty) => return Ok((number, 0)),
            Side::String(expr, text) if value.ty == Type::Date => date(expr, text)?,
            Side::Value(constant) => constant,
            _ => return not_supported(),
        };
        let comparable = constant.ty == value.ty || types::is_number(constant.ty) && types::is_number(value.ty);
        match types::constant(&constant) {
            Some(number) if comparable => Ok((number as i128, types::scale(constant.ty))),
            _ => not_supported(),
        }
    };
    let constants = list.iter().map(constant).collect::<Result<Vec<_>>>()?;
    types::one_of(value, &constants)
}

/// The constants of a list with numbers, if the value or one of them is a float.
fn floats(value: &Expr, list: &[ast::Expr], scope: &mut dyn Scope) -> Result<Option<Vec<Expr>>> {
    let mut constants = vec![];
    for expr in list {
        constants.push(match side(expr, scope)? {
            Side::Huge(number) if value.ty.is_float() => types::float(number as f64, value.ty),
            Side::String(expr, text) if value.ty.is_float() => float(expr, text, value.ty)?,
            Side::Value(constant) if types::constant(&constant).is_some() && (constant.ty.is_float() || types::is_number(constant.ty)) => constant,
            _ if value.ty.is_float() => return unsupported(format!("`{expr}` in a list for {}", value.ty)),
            _ => return Ok(None),
        });
    }
    let has_floats = value.ty.is_float() || types::is_number(value.ty) && constants.iter().any(|constant| constant.ty.is_float());
    Ok(has_floats.then_some(constants))
}

fn literal(expr: &ast::Expr, value: &ast::Value) -> Result<Expr> {
    match value {
        ast::Value::Boolean(value) => Ok(Expr::constant(*value as i64, Type::Boolean)),
        ast::Value::Number(text, false) => number(text).map_or_else(|| unsupported(format!("`{expr}` as a number with 64 bits")), Ok),
        _ => unsupported(expr),
    }
}

fn number(text: &str) -> Option<Expr> {
    if text.contains(['e', 'E']) {
        return Some(types::float(text.parse().ok()?, Type::Float64));
    }
    let Some((whole, fraction)) = text.split_once('.') else {
        let value = text.parse().ok()?;
        let ty = if i32::try_from(value).is_ok() { Type::Int32 } else { Type::Int64 };
        return Some(Expr::constant(value, ty));
    };
    let digits = u8::try_from(whole.len() + fraction.len()).ok().filter(|digits| *digits <= types::MAX_DIGITS)?;
    let ty = Type::Decimal { digits, scale: fraction.len() as u8 };
    Some(Expr::constant(format!("{whole}{fraction}").parse().ok()?, ty))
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

fn string(expr: &ast::Expr) -> Option<&ast::Value> {
    match expr {
        ast::Expr::Value(ast::ValueWithSpan { value: value @ ast::Value::SingleQuotedString(_), .. }) => Some(value),
        _ => None,
    }
}

/// Also understands `nan` and `inf`.
fn float(expr: &ast::Expr, text: &ast::Value, ty: Type) -> Result<Expr> {
    let number = if let ast::Value::SingleQuotedString(text) = text { text.trim().parse().ok() } else { None };
    number.map_or_else(|| unsupported(format!("`{expr}` as a number")), |number| Ok(types::float(number, ty)))
}

fn date(expr: &ast::Expr, text: &ast::Value) -> Result<Expr> {
    let days = if let ast::Value::SingleQuotedString(text) = text { dates::parse(text) } else { None };
    days.map_or_else(|| unsupported(format!("`{expr}` as a date")), |days| Ok(Expr::constant(days, Type::Date)))
}

/// A date plus or minus an interval of whole days, which is a date again.
fn moved(expr: &ast::Expr, date: Expr, interval: &ast::Interval, op: Arithmetic) -> Result<Expr> {
    let text = match &*interval.value {
        ast::Expr::Nested(inner) => inner.to_string(),
        ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::SingleQuotedString(text), .. }) => text.clone(),
        other => other.to_string(),
    };
    let is_plain = interval.leading_precision.is_none() && interval.last_field.is_none() && interval.fractional_seconds_precision.is_none();
    let Some((months, days)) = dates::interval(&text, interval.leading_field.as_ref()).filter(|_| is_plain) else {
        return unsupported(format!("`{interval}`"));
    };
    let sign = if op == Arithmetic::Subtract { -1 } else { 1 };
    match (date.ty, types::constant(&date)) {
        (Type::Date, Some(start)) => Ok(Expr::constant(dates::add(start, sign * months, sign * days), Type::Date)),
        (Type::Date, None) if months == 0 => types::arithmetic(op, date, Expr::constant(days, Type::Int32)),
        (Type::Date, None) => unsupported(format!("`{expr}`, because it adds months to dates that aren't constant")),
        _ => unsupported(expr),
    }
}

fn sql_type(ty: &DataType) -> Result<Type> {
    let decimal = |digits, scale| Type::Decimal { digits, scale };
    match ty {
        DataType::Int(None) | DataType::Integer(None) | DataType::Int4(None) => Ok(Type::Int32),
        DataType::BigInt(None) | DataType::Int8(None) => Ok(Type::Int64),
        DataType::Boolean | DataType::Bool => Ok(Type::Boolean),
        DataType::Float(ExactNumberInfo::None) | DataType::Real | DataType::Float4 => Ok(Type::Float32),
        DataType::Double(ExactNumberInfo::None) | DataType::DoublePrecision | DataType::Float8 => Ok(Type::Float64),
        DataType::Date => Ok(Type::Date),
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

fn is_aggregate(function: &ast::Function) -> bool {
    ["count", "sum", "avg", "min", "max"].contains(&&function.name.to_string().to_lowercase()[..])
}

fn aggregate(expr: &ast::Expr, function: &ast::Function, table: &mut TableScope) -> Result<Aggregate> {
    let FunctionArguments::List(list) = &function.args else { return unsupported(expr) };
    let [FunctionArg::Unnamed(argument)] = &list.args[..] else { return unsupported(expr) };
    let name = function.name.to_string();
    // This also rules out `DISTINCT`, `FILTER`, `OVER` and so on.
    if expr.to_string() != format!("{name}({argument})") {
        return unsupported(expr);
    }
    let name = name.to_lowercase();
    let value = match argument {
        FunctionArgExpr::Wildcard if name == "count" => return Ok(Aggregate::CountRows),
        FunctionArgExpr::Expr(value) => expression(value, table),
        _ => return unsupported(expr),
    };
    let of_numbers = |aggregate: fn(Expr) -> Aggregate, value: Expr, others: &[Type]| {
        let is_possible = types::is_number(value.ty) || others.contains(&value.ty);
        if value.ty.is_float() {
            // Their sums have 64 bits, also for smaller ones.
            types::cast(value, Type::Float64).map(aggregate)
        } else if is_possible { Ok(aggregate(value)) } else { unsupported(format!("`{expr}`, because it's of {}", value.ty)) }
    };
    match &name[..] {
        "count" => Ok(Aggregate::Count(value?)),
        "sum" => of_numbers(Aggregate::Sum, value?, &[Type::Boolean]),
        "avg" => of_numbers(Aggregate::Average, value?, &[]),
        "min" => Ok(Aggregate::Min(value?)),
        "max" => Ok(Aggregate::Max(value?)),
        _ => unsupported(expr),
    }
}
