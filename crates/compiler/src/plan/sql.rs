//! Writes expressions as SQL again, for people who want to know how a query runs. It isn't always what was in the statement, because it's what became of that. A function
//! that SQL doesn't have, or that hardly matters there, only gets a name.

use super::{Aggregate, Arithmetic, Comparison, Each, Expr, ExprKind, OfCounts, OfPairs, Precision, Rank, Reduce, SortKey, Spread, Type, WindowFunction, WindowPlace, WindowValue, aggregates::collected};
use crate::{
    Case, Encoding, FloatFunction, NumberForm, RowFunction, TextFunction, ZoneKind,
    calendar::DateFunction, from_float_order,
    intervals::{IntervalPart, simple_text},
    json_values::{Form, Shape},
    large::{self, LargeKind},
    lists::{Fold, ListKind, ListOrder, ListRow, write_list},
    printed, uuid,
};

fn sign_of(op: Arithmetic, is_float: bool) -> &'static str {
    match op {
        Arithmetic::Add => "+",
        Arithmetic::Subtract => "-",
        Arithmetic::Multiply => "*",
        Arithmetic::Divide if is_float => "/",
        Arithmetic::Divide | Arithmetic::Floor => "//",
        Arithmetic::Remainder | Arithmetic::Modulo => "%",
        Arithmetic::Power => "^",
        Arithmetic::Angle => unreachable!("this is a function"),
        Arithmetic::And => "&",
        Arithmetic::Or => "|",
        Arithmetic::Xor => "#",
        Arithmetic::ShiftLeft => "<<",
        Arithmetic::ShiftRight => ">>",
    }
}

/// What the columns are called.
type Names<'a> = &'a dyn Fn(usize) -> String;

/// Longer ones are cut.
const LONGEST: usize = 160;

/// A list has at most this many of its values.
const MOST_VALUES: usize = 5;

impl Expr {
    pub fn to_sql(&self, column: Names) -> String {
        shortened(self.sql(column))
    }

    fn sql(&self, column: Names) -> String {
        let of = |expr: &Expr| expr.sql(column);
        let function = |name: &str, values: &[Expr]| format!("{name}({})", values.iter().map(of).collect::<Vec<_>>().join(", "));
        match &self.kind {
            ExprKind::Column(number) => column(*number),
            ExprKind::InForm { value, form } => match form {
                NumberForm::Padded(_) => of(value),
                NumberForm::Bits(each) => format!("{}({})", if *each == 4 { "to_hex" } else { "to_binary" }, of(value)),
                NumberForm::Character => format!("chr({})", of(value)),
            },
            ExprKind::Rest(value) | ExprKind::Parsed { value, .. } | ExprKind::Cast(value) | ExprKind::FloatOrder(value) | ExprKind::FromFloatOrder(value) => of(value),
            ExprKind::OfText { function, value } => of_text(function, value, column),
            ExprKind::Constant(number) => constant(*number, self.ty),
            ExprKind::LargeConstant(number) => large::printed(*number, self.ty.scale()),
            ExprKind::Composite(columns) => function("struct", columns),
            ExprKind::Text(text) => match self.ty {
                Type::LargeDecimal { scale, .. } => large::printed(large::from_bytes(text.bytes()), scale),
                Type::List(of) => {
                    let mut list = String::new();
                    write_list(&mut list, crate::lists::List::new(*of, text.bytes())).expect("there's always room");
                    list
                }
                Type::Interval(_) => quoted(&simple_text(text.bytes())),
                Type::Blob => bytes_in_sql(text.bytes()),
                Type::Uuid => quoted(uuid::written(text.bytes()).as_bytes()),
                _ => quoted(text.bytes()),
            },
            ExprKind::Concat(parts) => parts.iter().map(|part| part.within(column)).collect::<Vec<_>>().join(" || "),
            ExprKind::OfRow { function: RowFunction::List { kind, .. }, values } => match (kind, &values[..]) {
                (ListRow::Make(_), _) => format!("[{}]", values.iter().map(of).collect::<Vec<_>>().join(", ")),
                (ListRow::Item, [value]) => of(value),
                (ListRow::Concat, _) => values.iter().map(|value| value.within(column)).collect::<Vec<_>>().join(" || "),
                (ListRow::Get, [list, place]) => format!("{}[{}]", list.within(column), of(place)),
                (ListRow::Any(op), [list, value]) => format!("{} {} ANY({})", value.within(column), sign(*op), of(list)),
                (kind, values) => function(&name_of(kind), values),
            },
            ExprKind::OfRow { function: RowFunction::Extreme { largest }, values } => function(if *largest { "greatest" } else { "least" }, values),
            ExprKind::OfRow { function: RowFunction::Like(_), values } => format!("{} LIKE {}", values[0].within(column), values[1..].iter().map(|value| value.within(column)).collect::<Vec<_>>().join(" || ")),
            ExprKind::OfRow { function: RowFunction::Large(of), values } => {
                let sides: Vec<String> = values.iter().map(|value| value.within(column)).collect();
                match (of.kind, &sides[..]) {
                    (LargeKind::Calculated { op, is_swapped, .. }, [first, second]) => {
                        let (left, right) = if is_swapped { (second, first) } else { (first, second) };
                        format!("{left} {} {right}", sign_of(op, false))
                    }
                    (LargeKind::DividedBy { op, divisor, .. }, [value]) => format!("{value} {} {divisor}", sign_of(op, false)),
                    (LargeKind::Rounded { .. }, [_]) => function("round", values),
                    (LargeKind::OfFloat { .. }, [value]) => format!("{value}::{}", of.ty().name()),
                    (LargeKind::Float { .. }, [value]) => format!("{value}::DOUBLE"),
                    (LargeKind::Whole, [value]) => format!("{value}::BIGINT"),
                    (LargeKind::Text { .. }, [value]) => format!("{value}::VARCHAR"),
                    (LargeKind::Abs { .. }, _) => function("abs", values),
                    (LargeKind::Piece { number }, _) => function(&format!("piece_{number}"), values),
                    (LargeKind::Pieces { .. }, [first, ..]) if let Some(sum) = sum_of_pieces(first) => sum,
                    (LargeKind::Pieces { .. }, _) => function("from_pieces", values),
                    (_, [value, ..]) => value.clone(),
                    _ => unreachable!("they have values"),
                }
            }
            ExprKind::OfRow { function: RowFunction::Json(change), values } => match change.name() {
                Ok(name) => function(name, values),
                Err(sign) => format!("{} {sign} {}", values[0].within(column), values[1].within(column)),
            },
            ExprKind::OfRow { function: RowFunction::Uuid, .. } => "uuid()".into(),
            ExprKind::OfRow { function: of, values } => function(&name_of(of), values),
            ExprKind::Reduced { list, others, reduce } => {
                let name = |number: usize| match number {
                    Reduce::RESULT => "r".into(),
                    Reduce::VALUE => "x".into(),
                    Reduce::PLACE => "i".into(),
                    _ => others[number - Reduce::OTHERS].within(column),
                };
                let start = reduce.start.map(|start| format!(", {}", of(&others[start])));
                format!("list_reduce({}, lambda r, x, i: {}{})", of(list), reduce.next.sql(&name), start.unwrap_or_default())
            }
            ExprKind::EachValue { list, others, each } => {
                let name = |number: usize| match number {
                    Each::VALUE => "x".into(),
                    Each::PLACE => "i".into(),
                    _ => others[number - Each::OTHERS].within(column),
                };
                let filter = each.filter.as_ref().map(|filter| format!(" if {}", filter.sql(&name)));
                format!("[{} for x in {}{}]", each.value.sql(&name), of(list), filter.unwrap_or_default())
            }
            ExprKind::Place => "the place in the table".into(),
            ExprKind::Null => "NULL".into(),
            ExprKind::Unknown => "(subquery)".into(),
            ExprKind::Case { condition, then, otherwise } => match &condition.kind {
                _ if otherwise.kind == ExprKind::Null && is_about_json(condition) => of(then),
                ExprKind::Not(inner) if matches!(&inner.kind, ExprKind::IsNull(value) if value == then) => format!("coalesce({}, {})", of(then), of(otherwise)),
                _ if otherwise.kind == ExprKind::Null => format!("CASE WHEN {} THEN {} END", of(condition), of(then)),
                _ => format!("CASE WHEN {} THEN {} ELSE {} END", of(condition), of(then), of(otherwise)),
            },
            ExprKind::Extreme { largest, left, right } => format!("{}({}, {})", if *largest { "greatest" } else { "least" }, of(left), of(right)),
            // What's stored for a `UBIGINT` is 2^63 smaller, but nobody else has to know about that.
            ExprKind::Arithmetic { op: Arithmetic::Subtract, left, right } if right.kind == ExprKind::Constant(i64::MIN) && let ExprKind::Cast(value) = &left.kind && value.ty == Type::UInt64 => of(value),
            ExprKind::Arithmetic { op: Arithmetic::Add, left, right } if right.kind == ExprKind::Constant(i64::MIN) && self.ty == Type::UInt64 => format!("{}::UBIGINT", left.within(column)),
            ExprKind::FloatArithmetic { op: Arithmetic::Angle, left, right } => format!("atan2({}, {})", of(left), of(right)),
            // The number for a row is made into a float, or the other side of a comparison into such a number.
            ExprKind::Arithmetic { op: Arithmetic::And, left, .. } if let ExprKind::Random { .. } = left.kind => "random()".into(),
            ExprKind::FloatArithmetic { op: Arithmetic::Multiply, left, .. } if let ExprKind::Convert(number) = &left.kind && is_random(number) => "random()".into(),
            ExprKind::Arithmetic { op, left, right } | ExprKind::FloatArithmetic { op, left, right } => {
                let is_float = matches!(self.kind, ExprKind::FloatArithmetic { .. });
                format!("{} {} {}", left.within(column), sign_of(*op, is_float), right.within(column))
            }
            ExprKind::OfDate { function, value } => match function {
                DateFunction::StartOfMonth => format!("date_trunc('month', {})", of(value)),
                DateFunction::StartOfQuarter => format!("date_trunc('quarter', {})", of(value)),
                DateFunction::StartOfYear => format!("date_trunc('year', {})", of(value)),
                DateFunction::AddMonths(months) => format!("{} + INTERVAL '{months} months'", value.within(column)),
                function => format!("{}({})", name_of(function), of(value)),
            },
            ExprKind::InZone { function, value } => match function.kind {
                ZoneKind::ToLocal | ZoneKind::ToUtc => format!("{} AT TIME ZONE '{}'", value.within(column), function.zone.name()),
                ZoneKind::Offset => format!("extract(timezone FROM {})", of(value)),
                ZoneKind::StartOf(_) => of(value),
            },
            ExprKind::Abs(value) => format!("abs({})", of(value)),
            ExprKind::CountBits(value) => format!("bit_count({})", of(value)),
            ExprKind::Random { of: value, .. } => format!("random_bits({})", of(value)),
            ExprKind::Hash(values) => function("hash", values),
            ExprKind::OfFloat { function, value } => match function {
                FloatFunction::Round(digits) => format!("round({}, {digits})", of(value)),
                function => {
                    let name = match function {
                        FloatFunction::SquareRoot => "sqrt".into(),
                        FloatFunction::Exponential => "exp".into(),
                        FloatFunction::Logarithm => "ln".into(),
                        FloatFunction::Logarithm2 => "log2".into(),
                        FloatFunction::Logarithm10 => "log10".into(),
                        FloatFunction::Truncate => "trunc".into(),
                        FloatFunction::CubeRoot => "cbrt".into(),
                        FloatFunction::Trigonometric(function) => name_of(function),
                        function => name_of(function),
                    };
                    format!("{name}({})", of(value))
                }
            },
            ExprKind::Convert(value) => format!("{}::{}", value.within(column), self.ty.name()),
            ExprKind::Compare { op, left, right } => {
                let side = |side: &Expr, other: &Expr| if let ExprKind::Constant(number) = side.kind { constant_next_to(number, other) } else { side.within(column) };
                format!("{} {} {}", side(left, right), sign(*op), side(right, left))
            }
            ExprKind::In { value, list } => format!("{} IN ({})", value.within(column), some(list.iter().map(|number| constant_next_to(*number, value)), list.len())),
            ExprKind::And(parts) => conjunction(parts, column),
            ExprKind::Or(parts) => parts.iter().map(|part| part.within(column)).collect::<Vec<_>>().join(" OR "),
            ExprKind::Not(inner) => match &inner.kind {
                ExprKind::IsNull(value) => format!("{} IS NOT NULL", value.within(column)),
                ExprKind::Constant(number) => (*number == 0).to_string(),
                ExprKind::OfText { function: TextFunction::Equals(other), value } => format!("{} <> {}", value.within(column), quoted(other)),
                ExprKind::OfText { function: TextFunction::Like(pattern), value } => format!("{} NOT LIKE '{}'", value.within(column), pattern.to_text()),
                _ => format!("NOT {}", inner.within(column)),
            },
            ExprKind::IsNull(value) => format!("{} IS NULL", value.within(column)),
        }
    }

    /// The same with brackets, if something else is around it.
    fn within(&self, column: Names) -> String {
        let text = self.sql(column);
        let is_single = match &self.kind {
            ExprKind::Cast(value) | ExprKind::Rest(value) | ExprKind::Parsed { value, .. } | ExprKind::InForm { value, form: NumberForm::Padded(_) } | ExprKind::FloatOrder(value) | ExprKind::FromFloatOrder(value) => return value.within(column),
            _ if text == "random()" => true,
            ExprKind::Concat(_) | ExprKind::Arithmetic { .. } | ExprKind::FloatArithmetic { .. } | ExprKind::Compare { .. } | ExprKind::In { .. } | ExprKind::And(_) | ExprKind::Or(_) | ExprKind::Not(_) | ExprKind::IsNull(_) | ExprKind::InZone { .. } => false,
            ExprKind::OfText { function, .. } => !matches!(function, TextFunction::Equals(_) | TextFunction::Within(_) | TextFunction::In(_) | TextFunction::Like(_) | TextFunction::Regex(_)),
            ExprKind::OfRow { function, .. } => !matches!(function, RowFunction::Like(_) | RowFunction::List { kind: ListRow::Any(_) | ListRow::Concat, .. }),
            ExprKind::OfDate { function, .. } => !matches!(function, DateFunction::AddMonths(_)),
            _ => true,
        };
        if is_single { text } else { format!("({text})") }
    }
}

impl SortKey {
    pub fn to_sql(&self, column: Names) -> String {
        format!("{}{}", self.expr.to_sql(column), if self.descending { " DESC" } else { "" })
    }
}

/// A large decimal is added up in [pieces](crate::large). Given the text of the first sum, this is the one of all of them.
fn sum_of_pieces(first: &str) -> Option<String> {
    first.strip_prefix("sum(piece_0(")?.strip_suffix("))").map(|value| format!("sum({value})"))
}

/// The texts of some aggregates, where those of pieces are a single one.
pub fn aggregates_to_sql(aggregates: &[Aggregate], column: Names) -> String {
    let texts = aggregates.iter().map(|aggregate| aggregate.to_sql(column));
    let is_first = |text: &String| !text.strip_prefix("sum(piece_").is_some_and(|rest| !rest.starts_with('0'));
    texts.filter(is_first).map(|text| sum_of_pieces(&text).unwrap_or(text)).collect::<Vec<_>>().join(", ")
}

impl Aggregate {
    pub fn to_sql(&self, column: Names) -> String {
        let of = |expr: &Expr| expr.to_sql(column);
        match self {
            Aggregate::CountRows => "count(*)".into(),
            Aggregate::Count(value) => format!("count({})", of(value)),
            Aggregate::ApproximateCount { of: value, precision: Precision::InFrame } => format!("count(DISTINCT {})", of(value)),
            Aggregate::ApproximateCount { of: value, .. } => format!("approx_count_distinct({})", of(value)),
            Aggregate::Sum(value) => format!("sum({})", of(value)),
            Aggregate::LargeSum(value) => format!("sum({})::DECIMAL(38)", of(value)),
            Aggregate::Average(value) => format!("avg({})", of(value)),
            Aggregate::Min(value) => format!("min({})", of(value)),
            Aggregate::Max(value) => format!("max({})", of(value)),
            Aggregate::Spread { of: value, kind } => {
                let name = match kind {
                    Spread::Variance { of_sample: true, is_root: true } => "stddev_samp",
                    Spread::Variance { of_sample: false, is_root: true } => "stddev_pop",
                    Spread::Variance { of_sample: true, is_root: false } => "var_samp",
                    Spread::Variance { of_sample: false, is_root: false } => "var_pop",
                    Spread::Skewness => "skewness",
                    Spread::Kurtosis { of_sample: true } => "kurtosis",
                    Spread::Kurtosis { of_sample: false } => "kurtosis_pop",
                };
                format!("{name}({})", of(value))
            }
            Aggregate::Pairs { of: pair, kind } => {
                let name = match kind {
                    OfPairs::Products(0) => "regr_sxx",
                    OfPairs::Products(1) => "regr_sxy",
                    OfPairs::Products(_) => "regr_syy",
                    OfPairs::Covariance { of_sample: true } => "covar_samp",
                    OfPairs::Covariance { of_sample: false } => "covar_pop",
                    OfPairs::Correlation => "corr",
                    OfPairs::Slope => "regr_slope",
                    OfPairs::Intercept => "regr_intercept",
                    OfPairs::Determination => "regr_r2",
                };
                format!("{name}({}, {})", of(&pair[1]), of(&pair[0]))
            }
            Aggregate::Product(value) => format!("product({})", of(value)),
            Aggregate::Bits { of: value, is_xor } => format!("{}({})", if *is_xor { "bit_xor" } else { "bit_or" }, of(value)),
            Aggregate::Ranked { of: value, rank, .. } => {
                let (Rank::Below(fraction) | Rank::Above(fraction) | Rank::Between(fraction) | Rank::First(fraction) | Rank::Last(fraction)) = rank;
                format!("quantile({}, {})", of(value), fraction.as_float())
            }
            Aggregate::OfCounts { of: value, kind } => {
                let name = match kind {
                    OfCounts::MostOften { .. } => "mode",
                    OfCounts::Values => "different_values",
                    OfCounts::Counts => "how_often",
                    OfCounts::Logarithms => "entropy",
                };
                format!("{name}({})", of(collected(value).0))
            }
            Aggregate::Distinct(inner) => inner.to_sql(column).replacen('(', "(DISTINCT ", 1),
            Aggregate::Concat(all) => {
                let (value, is_list) = collected(&all.text);
                let distinct = if all.is_distinct { "DISTINCT " } else { "" };
                let order = if all.order.is_empty() { String::new() } else { format!(" ORDER BY {}", all.order.iter().map(|key| key.to_sql(column)).collect::<Vec<_>>().join(", ")) };
                let limit = all.needed.map_or(String::new(), |needed| format!(" LIMIT {needed}"));
                if is_list { format!("array_agg({distinct}{}{order}{limit})", of(value)) } else { format!("string_agg({distinct}{}, {}{order})", of(value), quoted(all.separator.bytes())) }
            }
            Aggregate::Best(best) => {
                let order: Vec<String> = best.order.iter().filter(|key| key.expr.kind != ExprKind::Place).map(|key| key.to_sql(column)).collect();
                let order = if order.is_empty() { String::new() } else { format!(" ORDER BY {}", order.join(", ")) };
                format!("first({}{order}){}", of(&best.value), best.when.as_ref().map_or(String::new(), |when| format!(" FILTER (WHERE {})", of(when))))
            }
        }
    }
}

impl WindowFunction {
    /// Its rows are sorted by these keys.
    pub fn to_sql(&self, keys: &[SortKey], column: Names) -> String {
        let of = |expr: &Expr| expr.to_sql(column);
        let function = match &self.value {
            WindowValue::RowNumber => "row_number()".into(),
            WindowValue::Rank => "rank()".into(),
            WindowValue::DenseRank => "dense_rank()".into(),
            WindowValue::PercentRank => "percent_rank()".into(),
            WindowValue::CumeDist => "cume_dist()".into(),
            WindowValue::Ntile(parts) => format!("ntile({parts})"),
            WindowValue::Before { value, rows, .. } => match rows.kind {
                ExprKind::Constant(1) => format!("lag({})", of(value)),
                ExprKind::Constant(-1) => format!("lead({})", of(value)),
                ExprKind::Constant(rows) if rows < 0 => format!("lead({}, {})", of(value), -rows),
                _ => format!("lag({}, {})", of(value), of(rows)),
            },
            WindowValue::Of { place, value, .. } => match place {
                WindowPlace::First => format!("first_value({})", of(value)),
                WindowPlace::Last => format!("last_value({})", of(value)),
                WindowPlace::Nth(number) => format!("nth_value({}, {})", of(value), of(number)),
            },
            WindowValue::Aggregate(aggregate, _) => aggregate.to_sql(column),
        };
        let list = |keys: &[SortKey]| keys.iter().map(|key| key.to_sql(column)).collect::<Vec<_>>().join(", ");
        let partition = (self.partition > 0).then(|| format!("PARTITION BY {}", keys[..self.partition].iter().map(|key| of(&key.expr)).collect::<Vec<_>>().join(", ")));
        let order = (self.order > self.partition).then(|| format!("ORDER BY {}", list(&keys[self.partition..self.order])));
        format!("{function} OVER ({})", partition.into_iter().chain(order).collect::<Vec<_>>().join(" "))
    }
}

/// Whether a condition only makes sure that something in JSON is there, or that it has the right shape. If not, there's null, or an error, and nobody has to read that.
fn is_about_json(condition: &Expr) -> bool {
    let is_shape = |part: &Expr| matches!(&part.kind, ExprKind::OfText { function: TextFunction::Json(function), .. } if matches!(function.form, Form::Is(_)));
    match &condition.kind {
        _ if is_shape(condition) => true,
        ExprKind::Parsed { value, .. } => is_about_json(value),
        ExprKind::Compare { op: Comparison::Ne, left, .. } => matches!(&left.kind, ExprKind::Rest(found) if matches!(found.kind, ExprKind::OfText { function: TextFunction::Json(_), .. })),
        ExprKind::Case { condition, then, .. } => is_about_json(condition) && !then.find(is_shape).is_empty(),
        _ => false,
    }
}

fn of_text(function: &TextFunction, value: &Expr, column: Names) -> String {
    let (within, text) = (value.within(column), value.sql(column));
    let constant = |text: &[u8]| match value.ty {
        Type::LargeDecimal { scale, .. } => large::printed(large::from_bytes(text), scale),
        Type::Blob => bytes_in_sql(text),
        Type::Uuid => quoted(uuid::written(text).as_bytes()),
        _ => quoted(text),
    };
    match function {
        TextFunction::Equals(other) => format!("{within} = {}", constant(other)),
        TextFunction::Within(range) => {
            let end = |end: &Option<crate::TextEnd>, sign: &str| end.as_ref().map(|end| format!("{within} {sign}{} {}", if end.included { "=" } else { "" }, constant(&end.text)));
            end(&range.from, ">").into_iter().chain(end(&range.to, "<")).collect::<Vec<_>>().join(" AND ")
        }
        TextFunction::In(list) => format!("{within} IN ({})", some(list.texts().iter().map(|text| constant(text)), list.texts().len())),
        TextFunction::Like(pattern) => format!("{within} LIKE '{}'", pattern.to_text()),
        TextFunction::Length => format!("strlen({text})"),
        TextFunction::Characters => format!("length({text})"),
        TextFunction::Case(Case::Upper) => format!("upper({text})"),
        TextFunction::Case(Case::Lower) => format!("lower({text})"),
        TextFunction::Case(Case::WithoutAccents) => format!("strip_accents({text})"),
        TextFunction::JsonString => format!("to_json({text})"),
        TextFunction::Trim(_) => format!("trim({text})"),
        TextFunction::Substring(_) => format!("substring({text})"),
        TextFunction::Split { delimiter, number } => format!("split_part({text}, {}, {number})", quoted(delimiter.bytes())),
        TextFunction::Position(needle) => format!("strpos({text}, {})", quoted(needle.bytes())),
        TextFunction::Regex(regex) if regex.is_condition() => format!("{within} ~ '{}'", regex.pattern()),
        TextFunction::Regex(regex) => format!("regexp({text}, '{}')", regex.pattern()),
        TextFunction::Parse { ty, .. } => format!("{within}::{}", ty.name()),
        TextFunction::LargeDecimal { .. } | TextFunction::ReadInterval { .. } | TextFunction::ReadBytes | TextFunction::ReadUuid => format!("{within}::{}", function.ty().name()),
        TextFunction::IntervalPart { part: IntervalPart::Months, .. } => format!("months({text})"),
        TextFunction::IntervalPart { part: IntervalPart::Days, .. } => format!("days({text})"),
        TextFunction::IntervalPart { part: IntervalPart::Micros, .. } => format!("time({text})"),
        TextFunction::IntervalLength => format!("microseconds({text})"),
        TextFunction::IntervalText { .. } | TextFunction::UuidText => format!("{within}::VARCHAR"),
        TextFunction::Csv(_) => format!("csv({text})"),
        TextFunction::PathPart => format!("url_encode({text})"),
        TextFunction::Prefix(64) if matches!(value.ty, Type::Interval(_)) => format!("microseconds({text})"),
        TextFunction::Json(function) => {
            let value = format!("{within}{}", function.path_in_sql());
            match function.form {
                Form::Json | Form::Text | Form::Whole => value,
                Form::Cast(ty) if function.path.is_empty() => format!("{value}::{}", ty.name()),
                Form::Cast(ty) => format!("({value})::{}", ty.name()),
                Form::Kind => format!("json_type({value})"),
                Form::PlainKind => format!("json_typeof({value})"),
                Form::Length => format!("json_array_length({value})"),
                Form::Keys(_) => format!("json_keys({value})"),
                Form::Is(Shape::Array) => format!("{value} is an array"),
                Form::Is(Shape::Object) => format!("{value} is an object"),
                Form::Is(Shape::Either) => format!("{value} is an array or an object"),
                Form::Some => format!("json_path_exists({value})"),
                Form::Holds => format!("json_path_match({value})"),
            }
        }
        TextFunction::JsonContains(contains) if contains.is_at_top() => format!("{within} @> {}", quoted(contains.to_string().as_bytes())),
        TextFunction::JsonContains(contains) => format!("json_contains({text}, {})", quoted(contains.to_string().as_bytes())),
        TextFunction::List(function) => match &function.kind {
            ListKind::Length => format!("len({text})"),
            // Nobody has to know how it's calculated.
            ListKind::Numbers => text.to_string(),
            ListKind::Fold(Fold::Extreme { largest }) => format!("{}({text})", if *largest { "list_max" } else { "list_min" }),
            ListKind::Fold(fold) => format!("list_{}({text})", name_of(fold)),
            ListKind::Sorted(ListOrder::DISTINCT) => format!("list_distinct({text})"),
            ListKind::Sorted(order) => format!("{}({text}{})", if order.of_places { "list_grade_up" } else { "list_sort" }, if order.descending { ", 'DESC'" } else { "" }),
            ListKind::Turned => format!("list_reverse({text})"),
            ListKind::Flat => format!("flatten({text})"),
            _ => format!("{}({text})", name_of(function)),
        },
        TextFunction::CodePoint => format!("ascii({text})"),
        function => format!("{}({text})", name_of(function)),
    }
}

fn conjunction<'a>(conditions: impl IntoIterator<Item = &'a Expr>, column: Names) -> String {
    let text = |condition: &Expr| if let ExprKind::Or(_) = condition.kind { condition.within(column) } else { condition.sql(column) };
    conditions.into_iter().map(text).collect::<Vec<_>>().join(" AND ")
}

/// All of these conditions together.
pub fn all_to_sql<'a>(conditions: impl IntoIterator<Item = &'a Expr>, column: Names) -> String {
    shortened(conjunction(conditions, column))
}

/// The name in our code, such as `reverse` for `Reverse`, and `list_length` for `ListLength`.
/// Whether it's the number that a `random()` is made from.
fn is_random(expr: &Expr) -> bool {
    matches!(&expr.kind, ExprKind::Arithmetic { op: Arithmetic::And, left, .. } if matches!(left.kind, ExprKind::Random { .. }))
}

fn name_of(function: &impl std::fmt::Debug) -> String {
    let debug = format!("{function:?}");
    let name: String = debug.chars().take_while(|char| char.is_alphanumeric()).collect();
    name.char_indices().flat_map(|(at, char)| (char.is_uppercase() && at > 0).then_some('_').into_iter().chain(char.to_lowercase())).collect()
}

fn sign(op: Comparison) -> &'static str {
    match op {
        Comparison::Eq => "=",
        Comparison::Ne => "<>",
        Comparison::Lt => "<",
        Comparison::Le => "<=",
        Comparison::Gt => ">",
        Comparison::Ge => ">=",
    }
}

fn constant(number: i64, ty: Type) -> String {
    let text = printed(number, ty);
    if matches!(ty.without_zone(), Type::Date | Type::Timestamp | Type::TimestampNs | Type::Time | Type::TimeNs | Type::Interval(_)) { format!("'{text}'") } else { text }
}

/// One that's compared with a value. For floats, it stands for their order.
fn constant_next_to(number: i64, value: &Expr) -> String {
    match &value.kind {
        // Without the digits that only come from rounding.
        _ if is_random(value) => format!("{:.12}", number as f64 / (1_i64 << f64::MANTISSA_DIGITS) as f64).trim_end_matches('0').trim_end_matches('.').into(),
        ExprKind::FloatOrder(float) => constant(from_float_order(number, float.ty.stored()), float.ty),
        _ => constant(number, value.ty),
    }
}

/// `X'00ff'`
fn bytes_in_sql(bytes: &[u8]) -> String {
    format!("X'{}'", String::from_utf8_lossy(&Encoding::Hex.simple_encode(bytes)))
}

fn quoted(text: &[u8]) -> String {
    format!("'{}'", String::from_utf8_lossy(text).replace('\'', "''"))
}

/// The first ones of a list, given how many there are.
fn some(values: impl Iterator<Item = String>, count: usize) -> String {
    let more = (count > MOST_VALUES).then(|| format!("and {} more", count - MOST_VALUES));
    values.take(MOST_VALUES).chain(more).collect::<Vec<_>>().join(", ")
}

fn shortened(text: String) -> String {
    match text.char_indices().nth(LONGEST) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text,
    }
}
