//! A value that isn't needed never causes an error. Text that's put together is the hard case, because it's made for all rows at once, before
//! anything knows which of them need it. The same goes for lists, where a cast can also fail for only some of the values. These are random queries that
//! are compared with a simple interpreter.

use crate::common::*;
use runtime::{Error, MemoryColumn, MemoryTable, Type};
use std::{
    collections::BTreeMap,
    fmt,
    time::{Duration, Instant},
};

/// What a number is.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Int32,
    Int64,
    /// With 9 digits, 2 of them after the point. It's counted in hundredths.
    Decimal,
    Date,
}

const DECIMAL: Type = Type::Decimal { digits: 9, scale: 2 };

/// The columns with numbers, and what they are.
const NUMBERS: [(&str, Kind); 7] =
    [("x", Kind::Int32), ("y", Kind::Int32), ("n", Kind::Int32), ("b", Kind::Int64), ("c", Kind::Decimal), ("d", Kind::Date), ("f", Kind::Int64)];
/// Those with numbers as text, words, numbers with a comma between them, and dates as text.
const TEXTS: [&str; 4] = ["s", "t", "l", "e"];

#[derive(Clone)]
enum Number {
    Column(&'static str),
    Constant(i64),
    /// Both are whole numbers or both are decimals, or it's a date and a number of days. Fails if there's no result, or if it doesn't fit.
    Calculate(char, Box<Number>, Box<Number>),
    Abs(Box<Number>),
    /// Of a whole number. Fails if it's too large.
    Cast(Kind, Box<Number>),
    /// The text of a column as a number. Fails if it isn't one.
    Read(Kind, &'static str),
    /// The column with floats, which are whole numbers. Fails if it's too large.
    OfFloat(Kind),
    Year(Box<Number>),
    Length(Box<Text>),
    Case(Box<Condition>, Box<Number>, Box<Number>),
    Coalesce(Box<Number>, Box<Number>),
    /// The larger one, or the only one that isn't null.
    Greatest(Box<Number>, Box<Number>),
    /// How many values there are, which doesn't depend on what they are.
    Count(Box<List>),
    First(Box<List>),
}

/// A list of numbers with 32 bits.
#[derive(Clone)]
enum List {
    /// From a column with a text like `1,2,3`. Fails if one of them isn't a number.
    Split,
    /// The same from several texts.
    Read(Vec<Text>),
    Case(Box<Condition>, Box<List>, Box<List>),
    Coalesce(Box<List>, Box<List>),
}

#[derive(Clone)]
enum Text {
    Column(&'static str),
    Constant(&'static str),
    Concat(Vec<Part>),
    Case(Box<Condition>, Box<Text>, Box<Text>),
    /// The first one whose condition is true. Without the last one, it's null if none of them is.
    First(Vec<(Condition, Text)>, Option<Box<Text>>),
    /// These ignore nulls.
    Greatest(Box<Text>, Box<Text>),
    Joined(Box<Text>, Box<Number>),
    Replace(Box<Text>, Box<Text>, Box<Text>),
    Reverse(Box<Text>),
    /// Everything from the second character on, but only this many. Fails if that's a negative number.
    Substring(Box<Text>, Box<Number>),
    /// The values of a list that aren't null.
    Values(Box<List>),
}

#[derive(Clone)]
enum Part {
    Text(Text),
    Number(Number),
    Condition(Condition),
}

#[derive(Clone)]
enum Condition {
    /// Compared with a column, because constants can move to the other side, so that nothing has to be calculated.
    Compare(&'static str, Number, &'static str),
    Same(Text, Text),
    NotDistinct(Text, Text),
    And(Box<Condition>, Box<Condition>),
    Or(Box<Condition>, Box<Condition>),
    Not(Box<Condition>),
    IsNull(&'static str),
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", match self {
            Kind::Int32 => "INTEGER",
            Kind::Int64 => "BIGINT",
            Kind::Decimal => "DECIMAL(9, 2)",
            Kind::Date => "DATE",
        })
    }
}

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Number::Column(name) => write!(f, "{name}"),
            Number::Constant(number) => write!(f, "{number}"),
            Number::Calculate('/', a, b) => write!(f, "({a} // {b})"),
            Number::Calculate(op, a, b) => write!(f, "({a} {op} {b})"),
            Number::Abs(value) => write!(f, "abs({value})"),
            Number::Cast(kind, value) => write!(f, "CAST({value} AS {kind})"),
            Number::Read(kind, name) => write!(f, "CAST({name} AS {kind})"),
            Number::OfFloat(kind) => write!(f, "CAST(f AS {kind})"),
            Number::Year(date) => write!(f, "extract(year FROM {date})"),
            Number::Length(text) => write!(f, "length({text})"),
            Number::Case(condition, then, otherwise) => write!(f, "CASE WHEN {condition} THEN {then} ELSE {otherwise} END"),
            Number::Coalesce(a, b) => write!(f, "coalesce({a}, {b})"),
            Number::Greatest(a, b) => write!(f, "greatest({a}, {b})"),
            Number::Count(list) => write!(f, "len({list})"),
            Number::First(list) => write!(f, "({list})[1]"),
        }
    }
}

impl fmt::Display for List {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            List::Split => write!(f, "CAST(string_to_array(l, ',') AS INTEGER[])"),
            List::Read(texts) => write!(f, "CAST([{}] AS INTEGER[])", texts.iter().map(Text::to_string).collect::<Vec<_>>().join(", ")),
            List::Case(condition, then, otherwise) => write!(f, "CASE WHEN {condition} THEN {then} ELSE {otherwise} END"),
            List::Coalesce(a, b) => write!(f, "coalesce({a}, {b})"),
        }
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Text::Column(name) => write!(f, "{name}"),
            Text::Constant(text) => write!(f, "'{text}'"),
            Text::Concat(parts) => {
                let parts: Vec<String> = parts.iter().map(|part| match part {
                    Part::Text(text) => text.to_string(),
                    Part::Number(number) => number.to_string(),
                    Part::Condition(condition) => format!("({condition})"),
                }).collect();
                write!(f, "('' || {})", parts.join(" || "))
            }
            Text::Case(condition, then, otherwise) => write!(f, "CASE WHEN {condition} THEN {then} ELSE {otherwise} END"),
            Text::First(cases, otherwise) => {
                write!(f, "CASE")?;
                cases.iter().try_for_each(|(condition, value)| write!(f, " WHEN {condition} THEN {value}"))?;
                otherwise.iter().try_for_each(|otherwise| write!(f, " ELSE {otherwise}"))?;
                write!(f, " END")
            }
            Text::Greatest(a, b) => write!(f, "greatest({a}, {b})"),
            Text::Joined(a, b) => write!(f, "concat({a}, {b})"),
            Text::Replace(text, from, to) => write!(f, "replace({text}, {from}, {to})"),
            Text::Reverse(text) => write!(f, "reverse({text})"),
            Text::Substring(text, len) => write!(f, "substring({text}, 2, {len})"),
            Text::Values(list) => write!(f, "array_to_string({list}, '-')"),
        }
    }
}

impl fmt::Display for Condition {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Condition::Compare(op, value, column) => write!(f, "{value} {op} {column}"),
            Condition::Same(a, b) => write!(f, "{a} = {b}"),
            Condition::NotDistinct(a, b) => write!(f, "{a} IS NOT DISTINCT FROM {b}"),
            Condition::And(a, b) => write!(f, "({a} AND {b})"),
            Condition::Or(a, b) => write!(f, "({a} OR {b})"),
            Condition::Not(value) => write!(f, "NOT ({value})"),
            Condition::IsNull(name) => write!(f, "{name} IS NULL"),
        }
    }
}

impl Text {
    /// Without the conditions that make no difference, because both of their results are the same. So nobody needs them.
    fn simpler(&self) -> String {
        match self {
            Text::Case(condition, then, otherwise) => {
                let (then, otherwise) = (then.simpler(), otherwise.simpler());
                if then == otherwise { then } else { format!("CASE WHEN {condition} THEN {then} ELSE {otherwise} END") }
            }
            Text::First(cases, otherwise) => {
                let last = otherwise.as_ref().map_or("NULL".into(), |otherwise| otherwise.simpler());
                cases.iter().rev().fold(last, |rest, (condition, value)| {
                    let value = value.simpler();
                    if value == rest { rest } else { format!("CASE WHEN {condition} THEN {value} ELSE {rest} END") }
                })
            }
            Text::Reverse(text) => {
                let text = text.simpler();
                let constant = text.strip_prefix('\'').and_then(|rest| rest.strip_suffix('\'')).filter(|constant| !constant.contains('\''));
                constant.map_or_else(|| format!("reverse({text})"), |constant| format!("'{}'", constant.chars().rev().collect::<String>()))
            }
            _ => self.to_string(),
        }
    }
}

impl Kind {
    /// The result, if it exists.
    fn checked(self, exact: i128) -> Result<i128, Failed> {
        let most = match self {
            Kind::Int32 => i32::MAX as i128,
            Kind::Int64 => i64::MAX as i128,
            Kind::Decimal => 999_999_999,
            // The one after it is infinity in DuckDB.
            Kind::Date => i32::MAX as i128 - 1,
        };
        let least = if matches!(self, Kind::Int32 | Kind::Int64) { -most - 1 } else { -most };
        if (least..=most).contains(&exact) { Ok(exact) } else { Err(Failed) }
    }

    fn print(self, number: i128) -> String {
        match self {
            Kind::Int32 | Kind::Int64 => number.to_string(),
            Kind::Decimal => format!("{}{}.{:02}", if number < 0 { "-" } else { "" }, number.abs() / 100, number.abs() % 100),
            Kind::Date => {
                // From "chrono-Compatible Low-Level Date Algorithms" by Howard Hinnant: years start in March, and 400 of them always have as many days.
                let days = number + 719_468;
                let (era, day) = (days.div_euclid(146_097), days.rem_euclid(146_097));
                let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
                let day = day - (365 * year + year / 4 - year / 100);
                let month = (5 * day + 2) / 153;
                let day = day - (153 * month + 2) / 5 + 1;
                let month = if month < 10 { month + 3 } else { month - 9 };
                let year = year + era * 400 + (month <= 2) as i128;
                if year > 0 { format!("{year:04}-{month:02}-{day:02}") } else { format!("{:04}-{month:02}-{day:02} (BC)", 1 - year) }
            }
        }
    }
}

impl Number {
    fn kind(&self) -> Kind {
        let either = |a: &Number, b: &Number| if [a.kind(), b.kind()].contains(&Kind::Int64) { Kind::Int64 } else { a.kind() };
        match self {
            Number::Column(name) => NUMBERS.iter().find(|(other, _)| other == name).unwrap().1,
            Number::Constant(_) | Number::First(_) => Kind::Int32,
            Number::Cast(kind, _) | Number::Read(kind, _) | Number::OfFloat(kind) => *kind,
            Number::Calculate(_, date, _) if date.kind() == Kind::Date => Kind::Date,
            Number::Calculate(_, a, b) | Number::Case(_, a, b) | Number::Coalesce(a, b) | Number::Greatest(a, b) => either(a, b),
            Number::Abs(value) => value.kind(),
            Number::Year(_) | Number::Length(_) | Number::Count(_) => Kind::Int64,
        }
    }
}

/// Something that's needed can't be calculated.
struct Failed;
type Calculated<T> = Result<Option<T>, Failed>;

/// A row of the table, and whether something failed that we may calculate, although it isn't needed.
struct Row<'a> {
    numbers: [Option<i64>; NUMBERS.len()],
    texts: [Option<&'a str>; TEXTS.len()],
    may_fail: bool,
}

impl Row<'_> {
    fn number(&self, name: &str) -> Option<i128> {
        self.numbers[NUMBERS.iter().position(|(other, _)| *other == name).unwrap()].map(i128::from)
    }

    fn text(&self, name: &str) -> Option<String> {
        self.texts[TEXTS.iter().position(|other| *other == name)?].map(String::from)
    }

    fn is_null(&self, name: &str) -> bool {
        if TEXTS.contains(&name) { self.text(name).is_none() } else { self.number(name).is_none() }
    }

    /// Of all of these, even if one of them is null.
    fn both<A, B>(a: Calculated<A>, b: Calculated<B>) -> Result<(Option<A>, Option<B>), Failed> {
        Ok((a?, b?))
    }

    /// Both, or null if one of them is. Then nobody needs the other one, for example if statistics already say so. But we may calculate it.
    fn zip<A, B>(&mut self, a: Calculated<A>, b: Calculated<B>) -> Calculated<(A, B)> {
        match (a, b) {
            (Ok(None), Err(Failed)) | (Err(Failed), Ok(None)) => {
                self.may_fail = true;
                Ok(None)
            }
            (a, b) => Ok(a?.zip(b?)),
        }
    }

    fn of_number(&mut self, value: &Number) -> Calculated<i128> {
        let kind = value.kind();
        match value {
            Number::Column(name) => Ok(self.number(name)),
            Number::Constant(number) => Ok(Some(*number as i128)),
            Number::Calculate(op, a, b) => {
                let (a, b) = (self.of_number(a), self.of_number(b));
                let calculate = |(a, b): (i128, i128)| kind.checked(match op {
                    '+' => a + b,
                    '-' => a - b,
                    '*' => a * b,
                    _ if b == 0 => return Err(Failed),
                    '/' => a / b,
                    _ => a % b,
                });
                self.zip(a, b)?.map(calculate).transpose()
            }
            Number::Abs(value) => self.of_number(value)?.map(|number| kind.checked(number.abs())).transpose(),
            Number::Cast(_, value) => self.of_number(value)?.map(|number| kind.checked(if kind == Kind::Decimal { number * 100 } else { number })).transpose(),
            Number::Read(_, name) => self.text(name).map(|text| read(kind, &text)).transpose(),
            Number::OfFloat(_) => self.number("f").map(|number| kind.checked(number)).transpose(),
            Number::Year(date) => Ok(self.of_number(date)?.map(|date| {
                let printed = Kind::Date.print(date);
                let year = printed[..printed.find('-').unwrap()].parse::<i128>().unwrap();
                if printed.ends_with("(BC)") { 1 - year } else { year }
            })),
            Number::Length(text) => Ok(self.of_text(text)?.map(|text| text.len() as i128)),
            Number::Case(condition, then, otherwise) => if self.is_true(condition)? { self.of_number(then) } else { self.of_number(otherwise) },
            Number::Coalesce(a, b) => if self.is_null_number(a)? { self.of_number(b) } else { self.of_number(a) },
            Number::Greatest(a, b) => Row::both(self.of_number(a), self.of_number(b)).map(|(a, b)| a.max(b)),
            Number::Count(list) => Ok(self.of_list(list)?.map(|numbers| {
                self.may_fail |= numbers.iter().any(Result::is_err);
                numbers.len() as i128
            })),
            Number::First(list) => {
                let Some(numbers) = self.of_list(list)? else { return Ok(None) };
                self.may_fail |= numbers.iter().any(Result::is_err);
                numbers.into_iter().next().unwrap_or(Ok(None))
            }
        }
    }

    /// Each of the values on its own, because not all of them may be needed.
    fn of_list(&mut self, value: &List) -> Calculated<Vec<Calculated<i128>>> {
        match value {
            List::Split => Ok(self.text("l").map(|text| text.split(',').filter(|part| !part.is_empty()).map(|part| read(Kind::Int32, part).map(Some)).collect())),
            List::Read(texts) => {
                let texts: Vec<Calculated<String>> = texts.iter().map(|text| self.of_text(text)).collect();
                Ok(Some(texts.into_iter().map(|text| text?.map(|text| read(Kind::Int32, &text)).transpose()).collect()))
            }
            List::Case(condition, then, otherwise) => if self.is_true(condition)? { self.of_list(then) } else { self.of_list(otherwise) },
            List::Coalesce(a, b) => if self.are_null(a)? { self.of_list(b) } else { self.of_list(a) },
        }
    }

    fn of_text(&mut self, value: &Text) -> Calculated<String> {
        match value {
            Text::Column(name) => Ok(self.text(name)),
            Text::Constant(text) => Ok(Some(text.to_string())),
            Text::Concat(parts) => {
                let parts: Vec<Calculated<String>> = parts.iter().map(|part| match part {
                    Part::Text(text) => self.of_text(text),
                    Part::Number(number) => Ok(self.of_number(number)?.map(|value| number.kind().print(value))),
                    Part::Condition(condition) => Ok(self.of_condition(condition)?.map(|value| value.to_string())),
                }).collect();
                parts.into_iter().fold(Ok(Some(String::new())), |all, part| Ok(self.zip(all, part)?.map(|(all, part)| all + &part)))
            }
            Text::Case(condition, then, otherwise) => match self.is_true(condition) {
                Err(Failed) if then.simpler() == otherwise.simpler() => {
                    self.may_fail = true;
                    self.of_text(then)
                }
                is_true => if is_true? { self.of_text(then) } else { self.of_text(otherwise) },
            },
            Text::First(cases, otherwise) => match &cases[..] {
                [] => otherwise.as_ref().map_or(Ok(None), |otherwise| self.of_text(otherwise)),
                [(condition, value), rest @ ..] => {
                    let rest = Text::First(rest.to_vec(), otherwise.clone());
                    self.of_text(&Text::Case(Box::new(condition.clone()), Box::new(value.clone()), Box::new(rest)))
                }
            },
            Text::Greatest(a, b) => Row::both(self.of_text(a), self.of_text(b)).map(|(a, b)| a.max(b)),
            Text::Joined(a, b) => {
                // Whether one of them is null can be known without calculating it.
                let (of_a, of_b) = (self.of_text(a), self.of_number(b));
                self.may_fail |= of_a.is_err() || of_b.is_err();
                let of_a = if self.is_null_text(a)? { None } else { of_a? };
                let of_b = if self.is_null_number(b)? { None } else { of_b? };
                Ok(Some(of_a.unwrap_or_default() + &of_b.map_or(String::new(), |value| b.kind().print(value))))
            }
            Text::Replace(text, from, to) => {
                let (text, from, to) = (self.of_text(text), self.of_text(from), self.of_text(to));
                let of = self.zip(from, to);
                Ok(self.zip(text, of)?.map(|(text, (from, to))| if from.is_empty() { text } else { text.replace(&from, &to) }))
            }
            Text::Reverse(text) => Ok(self.of_text(text)?.map(|text| text.chars().rev().collect())),
            Text::Substring(text, len) => {
                let (text, len) = (self.of_text(text), self.of_number(len));
                // That it's negative is wrong in any case, but we may not look at it if there's no text.
                self.may_fail |= matches!((&text, &len), (Ok(None), Ok(Some(..0))));
                let part = |(text, len): (String, i128)| if len < 0 { Err(Failed) } else { Ok(text.chars().skip(1).take(len.min(1 << 40) as usize).collect()) };
                self.zip(text, len)?.map(part).transpose()
            }
            Text::Values(list) => {
                let Some(numbers) = self.of_list(list)? else { return Ok(None) };
                let numbers = numbers.into_iter().collect::<Result<Vec<Option<i128>>, Failed>>()?;
                Ok(Some(numbers.iter().flatten().map(i128::to_string).collect::<Vec<_>>().join("-")))
            }
        }
    }

    /// Whether a text is null, or would be if everything could be calculated. That only fails if it depends on a condition that does.
    fn is_null_text(&mut self, value: &Text) -> Result<bool, Failed> {
        match value {
            Text::Column(name) => Ok(self.is_null(name)),
            Text::Constant(_) | Text::Joined(..) => Ok(false),
            Text::Values(list) => self.are_null(list),
            Text::Concat(parts) => {
                let mut is_null = |part: &Part| match part {
                    Part::Text(text) => self.is_null_text(text),
                    Part::Number(number) => self.is_null_number(number),
                    Part::Condition(condition) => Ok(self.of_condition(condition)?.is_none()),
                };
                any(parts.iter().map(|part| is_null(part)).collect())
            }
            Text::Replace(text, from, to) => any(vec![self.is_null_text(text), self.is_null_text(from), self.is_null_text(to)]),
            Text::Reverse(text) => self.is_null_text(text),
            Text::Substring(text, len) => any(vec![self.is_null_text(text), self.is_null_number(len)]),
            Text::Greatest(a, b) => Ok(self.is_null_text(a)? && self.is_null_text(b)?),
            Text::Case(condition, then, otherwise) => {
                let condition = self.is_true(condition);
                let [then, otherwise] = [then, otherwise].map(|text| self.is_null_text(text));
                one_of(condition, then, otherwise)
            }
            Text::First(cases, otherwise) => {
                let last = otherwise.as_ref().map_or(Ok(true), |otherwise| self.is_null_text(otherwise));
                cases.iter().rev().fold(last, |rest, (condition, value)| {
                    let (condition, value) = (self.is_true(condition), self.is_null_text(value));
                    one_of(condition, value, rest)
                })
            }
        }
    }

    fn is_null_number(&mut self, value: &Number) -> Result<bool, Failed> {
        match value {
            Number::Column(name) | Number::Read(_, name) => Ok(self.is_null(name)),
            Number::OfFloat(_) => Ok(self.is_null("f")),
            Number::Constant(_) => Ok(false),
            Number::Calculate(_, a, b) => any(vec![self.is_null_number(a), self.is_null_number(b)]),
            Number::Abs(value) | Number::Cast(_, value) | Number::Year(value) => self.is_null_number(value),
            Number::Length(text) => self.is_null_text(text),
            Number::Count(list) => self.are_null(list),
            // There may be none, or the first one can be null.
            Number::First(_) => Ok(self.of_number(value)?.is_none()),
            Number::Coalesce(a, b) | Number::Greatest(a, b) => Ok(self.is_null_number(a)? && self.is_null_number(b)?),
            Number::Case(condition, then, otherwise) => {
                let condition = self.is_true(condition);
                let [then, otherwise] = [then, otherwise].map(|value| self.is_null_number(value));
                one_of(condition, then, otherwise)
            }
        }
    }

    /// Whether there's no list at all.
    fn are_null(&mut self, value: &List) -> Result<bool, Failed> {
        match value {
            List::Split => Ok(self.is_null("l")),
            List::Read(_) => Ok(false),
            List::Case(condition, then, otherwise) => {
                let condition = self.is_true(condition);
                let [then, otherwise] = [then, otherwise].map(|list| self.are_null(list));
                one_of(condition, then, otherwise)
            }
            List::Coalesce(a, b) => Ok(self.are_null(a)? && self.are_null(b)?),
        }
    }

    /// As a condition, where null is the same as false. As soon as it's decided, nothing else is needed.
    fn is_true(&mut self, condition: &Condition) -> Result<bool, Failed> {
        self.is_exactly(true, condition)
    }

    /// Whether it's true, or whether it's false. It's neither if it's null.
    fn is_exactly(&mut self, wanted: bool, condition: &Condition) -> Result<bool, Failed> {
        match condition {
            Condition::And(a, b) | Condition::Or(a, b) => {
                // One side is enough for `OR` to be true, and for `AND` to be false.
                let decides = matches!(condition, Condition::Or(..)) == wanted;
                match self.is_exactly(wanted, a) {
                    // This makes no difference if the right side decides it, for example if statistics already say so.
                    Err(Failed) => {
                        self.may_fail = true;
                        if self.is_exactly(wanted, b)? == decides { Ok(decides) } else { Err(Failed) }
                    }
                    Ok(is_it) if is_it == decides => {
                        self.may_fail |= self.of_condition(a).is_err();
                        Ok(decides)
                    }
                    Ok(_) => self.is_exactly(wanted, b),
                }
            }
            Condition::Not(value) => self.is_exactly(!wanted, value),
            _ => Ok(self.of_condition(condition)? == Some(wanted)),
        }
    }

    /// If its value matters, everything may be calculated, but it's only necessary as long as no side decides it.
    fn of_condition(&mut self, condition: &Condition) -> Calculated<bool> {
        match condition {
            Condition::Compare(op, value, column) => {
                let (value, column) = (self.of_number(value), Ok(self.number(column)));
                Ok(self.zip(value, column)?.map(|(a, b)| match *op {
                    "<" => a < b,
                    ">=" => a >= b,
                    _ => a != b,
                }))
            }
            Condition::Same(a, b) => {
                let (a, b) = (self.of_text(a), self.of_text(b));
                Ok(self.zip(a, b)?.map(|(a, b)| a == b))
            }
            // If one of them is null, all that matters is whether the other one is, too.
            Condition::NotDistinct(a, b) => match (self.of_text(a), self.of_text(b)) {
                (Ok(None), Err(Failed)) => {
                    self.may_fail = true;
                    self.is_null_text(b).map(Some)
                }
                (Err(Failed), Ok(None)) => {
                    self.may_fail = true;
                    self.is_null_text(a).map(Some)
                }
                (a, b) => Row::both(a, b).map(|(a, b)| Some(a == b)),
            },
            Condition::And(a, b) | Condition::Or(a, b) => {
                let decides = matches!(condition, Condition::Or(..));
                let (a, b) = (self.of_condition(a), self.of_condition(b));
                if [&a, &b].iter().any(|side| matches!(side, Ok(Some(value)) if *value == decides)) {
                    self.may_fail |= a.is_err() || b.is_err();
                    return Ok(Some(decides));
                }
                Ok(a?.and(b?))
            }
            Condition::Not(value) => Ok(self.of_condition(value)?.map(|value| !value)),
            Condition::IsNull(name) => Ok(Some(self.is_null(name))),
        }
    }
}

/// What a text stands for. Dates have the form `2020-01-07`.
fn read(kind: Kind, text: &str) -> Result<i128, Failed> {
    let number = |text: &str| text.parse::<i128>().map_err(|_| Failed);
    match kind {
        Kind::Date => number(text.strip_prefix("2020-01-").ok_or(Failed)?).map(|day| FIRST_OF_2020 + day - 1),
        Kind::Decimal => kind.checked(number(text)? * 100),
        _ => kind.checked(number(text)?),
    }
}

const FIRST_OF_2020: i128 = 18_262;

/// Whether one of these is true. If so, the others don't matter.
fn any(all: Vec<Result<bool, Failed>>) -> Result<bool, Failed> {
    if all.iter().any(|value| matches!(value, Ok(true))) { Ok(true) } else { all.into_iter().try_fold(false, |any, value| Ok(any || value?)) }
}

/// The one that a condition picks. If it can't be calculated, that makes no difference if both are true.
fn one_of(condition: Result<bool, Failed>, then: Result<bool, Failed>, otherwise: Result<bool, Failed>) -> Result<bool, Failed> {
    match (condition, then, otherwise) {
        (_, Ok(true), Ok(true)) => Ok(true),
        (condition, then, otherwise) => if condition? { then } else { otherwise },
    }
}

impl Condition {
    /// The conditions that all have to be true.
    fn parts(&self) -> Vec<&Condition> {
        if let Condition::And(a, b) = self { [a.parts(), b.parts()].concat() } else { vec![self] }
    }
}

/// Makes random expressions. Some of them come from earlier ones, because what's calculated once may be used several times, also where it's needed and where
/// it isn't.
struct Generator<'a> {
    random: &'a mut Random,
    numbers: Vec<Number>,
    texts: Vec<Text>,
    conditions: Vec<Condition>,
}

impl Generator<'_> {
    /// An earlier one of these, now and then.
    fn known<T: Clone>(&mut self, of: impl Fn(&Self) -> &Vec<T>, fits: impl Fn(&T) -> bool) -> Option<T> {
        if self.random.below(5) > 0 {
            return None;
        }
        let known: Vec<T> = of(self).iter().filter(|value| fits(value)).cloned().collect();
        (!known.is_empty()).then(|| self.random.pick(&known).clone())
    }

    /// Any whole number, a decimal or a date.
    fn any_number(&mut self, depth: usize) -> Number {
        let kind = *self.random.pick(&[Kind::Int32, Kind::Int32, Kind::Int64, Kind::Int64, Kind::Decimal, Kind::Date]);
        self.number(kind, depth)
    }

    /// For 64 bits, it can also have only 32.
    fn number(&mut self, kind: Kind, depth: usize) -> Number {
        let fits = move |number: &Number| number.kind() == kind || (number.kind(), kind) == (Kind::Int32, Kind::Int64);
        if let Some(number) = self.known(|generator| &generator.numbers, fits) {
            return number;
        }
        let inner = depth.saturating_sub(1);
        let number = |generator: &mut Self, kind: Kind| Box::new(generator.number(kind, inner));
        let whole = |generator: &mut Self| *generator.random.pick(&[Kind::Int32, Kind::Int64]);
        let new = match self.random.below(if depth == 0 { 6 } else { 14 }) {
            0 | 1 => Number::Column(self.random.pick(&NUMBERS.iter().filter(|(name, of)| *of == kind && *name != "f").collect::<Vec<_>>()).0),
            2 => Number::Read(kind, if kind == Kind::Date { "e" } else { "s" }),
            3..6 | 9 if kind == Kind::Date => Number::Calculate(*self.random.pick(&['+', '-']), number(self, kind), if depth == 0 { Box::new(Number::Column("n")) } else { let of = whole(self); number(self, of) }),
            3..6 | 9 if kind == Kind::Decimal => match self.random.below(3) {
                0 => Number::Abs(number(self, kind)),
                _ => { let of = whole(self); Number::Cast(kind, number(self, of)) }
            },
            3 | 4 => {
                let op = *self.random.pick(&['+', '-', '*', '*', '/', '%']);
                let right = if self.random.below(2) == 0 { Box::new(Number::Constant(1 + self.random.below(9) as i64)) } else { number(self, kind) };
                Number::Calculate(op, number(self, kind), right)
            }
            5 => Number::OfFloat(kind),
            6 | 7 => Number::Case(Box::new(self.condition(inner)), number(self, kind), number(self, kind)),
            8 => Number::Coalesce(number(self, kind), number(self, kind)),
            10 => Number::Greatest(number(self, kind), number(self, kind)),
            11 if kind == Kind::Int64 => match self.random.below(3) {
                0 => Number::Year(number(self, Kind::Date)),
                1 => Number::Length(Box::new(self.text(inner))),
                _ => Number::Count(Box::new(self.list(inner))),
            },
            11 if kind == Kind::Int32 => Number::First(Box::new(self.list(inner))),
            12 if matches!(kind, Kind::Int32 | Kind::Int64) => Number::Cast(kind, number(self, Kind::Int64)),
            13 if matches!(kind, Kind::Int32 | Kind::Int64) => Number::Abs(number(self, kind)),
            _ => Number::Column(self.random.pick(&NUMBERS.iter().filter(|(name, of)| *of == kind && *name != "f").collect::<Vec<_>>()).0),
        };
        self.numbers.push(new.clone());
        new
    }

    fn text(&mut self, depth: usize) -> Text {
        if let Some(text) = self.known(|generator| &generator.texts, |_| true) {
            return text;
        }
        let inner = depth.saturating_sub(1);
        let text = |generator: &mut Self| Box::new(generator.text(inner));
        let new = match self.random.below(if depth == 0 { 3 } else { 20 }) {
            17..20 => {
                let cases = (0..2 + self.random.below(4)).map(|_| (self.condition(inner), self.text(inner))).collect();
                Text::First(cases, (self.random.below(3) > 0).then(|| text(self)))
            }
            0 => Text::Column(*self.random.pick(&["s", "t", "e"])),
            1 => Text::Constant(*self.random.pick(&["", "a", "1", "a longer text"])),
            2..7 => {
                let part = |generator: &mut Self| match generator.random.below(8) {
                    0 => Part::Condition(generator.condition(inner)),
                    1 | 2 => Part::Text(generator.text(inner)),
                    _ => Part::Number(generator.any_number(inner)),
                };
                Text::Concat((0..1 + self.random.below(3)).map(|_| part(self)).collect())
            }
            7 => Text::Greatest(text(self), text(self)),
            8 => Text::Joined(text(self), Box::new(self.any_number(inner))),
            9 => Text::Replace(text(self), text(self), text(self)),
            10 => Text::Reverse(text(self)),
            11 => Text::Substring(text(self), Box::new(self.number(Kind::Int32, inner))),
            12 | 13 => Text::Values(Box::new(self.list(inner))),
            _ => Text::Case(Box::new(self.condition(inner)), text(self), text(self)),
        };
        self.texts.push(new.clone());
        new
    }

    fn list(&mut self, depth: usize) -> List {
        let inner = depth.saturating_sub(1);
        match self.random.below(if depth == 0 { 3 } else { 6 }) {
            0 | 1 => List::Split,
            // A constant that isn't a number would be an error right away.
            2 => {
                let mut text = || if self.random.below(3) > 0 { Text::Column("s") } else { Text::Case(Box::new(self.condition(inner)), Box::new(Text::Column("s")), Box::new(Text::Column("s"))) };
                List::Read((0..1 + inner % 3).map(|_| text()).collect())
            }
            3 | 4 => List::Case(Box::new(self.condition(inner)), Box::new(self.list(inner)), Box::new(self.list(inner))),
            _ => List::Coalesce(Box::new(self.list(inner)), Box::new(self.list(inner))),
        }
    }

    fn condition(&mut self, depth: usize) -> Condition {
        if let Some(condition) = self.known(|generator| &generator.conditions, |_| true) {
            return condition;
        }
        let inner = depth.saturating_sub(1);
        let new = match self.random.below(if depth == 0 { 7 } else { 12 }) {
            0..3 => Condition::IsNull(*self.random.pick(&["x", "y", "n", "b", "c", "d", "s", "t"])),
            3 | 4 => {
                let value = self.any_number(inner);
                let column = match value.kind() {
                    Kind::Int32 | Kind::Int64 => *self.random.pick(&["n", "b"]),
                    Kind::Decimal => "c",
                    Kind::Date => "d",
                };
                Condition::Compare(*self.random.pick(&["<", ">=", "<>"]), value, column)
            }
            5 => Condition::Same(self.text(inner), self.text(inner)),
            6 => Condition::NotDistinct(self.text(inner), self.text(inner)),
            7 | 8 => Condition::And(Box::new(self.condition(inner)), Box::new(self.condition(inner))),
            9 | 10 => Condition::Or(Box::new(self.condition(inner)), Box::new(self.condition(inner))),
            _ => Condition::Not(Box::new(self.condition(inner))),
        };
        self.conditions.push(new.clone());
        new
    }
}

/// Prints a query if something panics while it runs.
struct Running(String);

impl Drop for Running {
    fn drop(&mut self) {
        if std::thread::panicking() {
            println!("This happened in {}", self.0);
        }
    }
}

/// What a query does with the values.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Form {
    Rows,
    /// Text from a subquery is only made where it's needed, too.
    Subquery,
    /// The one of the next row.
    Next,
    Sorted,
    /// How many rows have the same one.
    Groups,
    /// Only some of the last rows, from the last one on.
    Limit,
    /// The same, but they are found with a window function.
    Qualify,
}

/// How many rows these skip, and how many they return.
const SKIPPED: usize = 2;
const RETURNED: usize = 5;

/// `NEEDED_SEED` and `NEEDED_QUERIES` are for longer hunts. If it's less than 10 queries, they are printed.
#[test]
fn random_values() {
    let seeds = random::seeds("NEEDED_SEED", "NEEDED_QUERIES", 2000);
    let count = seeds.clone().count();
    let mut engines = filtering_engines();
    let (mut failed, mut returned, mut too_large) = (0, 0, 0);
    for seed in seeds {
        let mut random = Random(seed);
        // Only a few rows have something that fails, so that most queries that don't need it return something.
        let rows = *random.pick(&[1, 5, 40, 3000]);
        let is_bad = |random: &mut Random| random.below(rows.min(20) * 6) == 0;
        // Hardly any of them are 0, because that's what a mistake could leave in place of another number.
        let int = |bad: i64, random: &mut Random| match random.below(12) {
            _ if is_bad(random) => Some(bad),
            0 | 1 => None,
            2 => Some(-1 - random.below(3) as i64),
            3 => Some(0),
            _ => Some(1 + random.below(9) as i64),
        };
        let mut numbers: [Vec<Option<i64>>; NUMBERS.len()] = NUMBERS.map(|(name, kind)| (0..rows).map(|_| match kind {
            _ if name == "f" => int(*random.pick(&[10_000_000_000, 1 << 62]), &mut random),
            Kind::Int32 => int(i32::MAX as i64, &mut random),
            Kind::Int64 => int(*random.pick(&[i64::MAX, i64::MIN, 10_000_000_000]), &mut random),
            Kind::Decimal => int(0, &mut random).map(|number| number * 100 + 25),
            Kind::Date => int(0, &mut random).map(|number| FIRST_OF_2020 as i64 + number * 40),
        }).collect());
        let several = |random: &mut Random| {
            let count = random.below(4);
            let mut parts: Vec<String> = (0..count).map(|_| (1 + random.below(9)).to_string()).collect();
            if count > 0 && is_bad(random) {
                parts[random.below(count)] = "bad".into();
            }
            parts.join(",")
        };
        let mut texts: [Vec<Option<String>>; TEXTS.len()] = TEXTS.map(|name| (0..rows).map(|_| (random.below(6) > 0).then(|| match name {
            "t" => ["", "a", "1", "another long text"][random.below(4)].to_string(),
            "l" => several(&mut random),
            _ if is_bad(&mut random) => "bad".to_string(),
            "e" => format!("2020-01-{:02}", 1 + random.below(31)),
            _ => (1 + random.below(9)).to_string(),
        })).collect());
        // If statistics say that a column is always null, less has to be calculated to know what comes out.
        numbers.iter_mut().filter(|values| values.iter().all(Option::is_none)).for_each(|values| values[0] = Some(2));
        texts.iter_mut().zip(TEXTS).filter(|(values, _)| values.iter().all(Option::is_none)).for_each(|(values, name)| values[0] = Some(if name == "e" { "2020-01-03" } else { "3" }.into()));
        let mut columns: Vec<(String, MemoryColumn)> = vec![("row".into(), MemoryColumn::int64(&(0..rows as i64).collect::<Vec<_>>()))];
        columns.extend(NUMBERS.iter().zip(&numbers).map(|((name, kind), values)| {
            let ty = match kind {
                _ if *name == "f" => return (name.to_string(), MemoryColumn::nullable(Type::Float64, &values.iter().map(|value| value.map(|value| (value as f64).to_bits() as i64)).collect::<Vec<_>>())),
                Kind::Int32 => Type::Int32,
                Kind::Int64 => Type::Int64,
                Kind::Decimal => DECIMAL,
                Kind::Date => Type::Date,
            };
            (name.to_string(), MemoryColumn::nullable(ty, values))
        }));
        columns.extend(TEXTS.iter().zip(&texts).map(|(name, values)| (name.to_string(), MemoryColumn::text(values))));

        let mut generator = Generator { random: &mut random, numbers: vec![], texts: vec![], conditions: vec![] };
        let depth = 1 + generator.random.below(4);
        let value = generator.text(depth);
        // The second one often has the same parts.
        let second = if generator.random.below(3) == 0 { Text::Concat(vec![Part::Number(generator.any_number(1))]) } else { generator.text(2) };
        let filters: Vec<Condition> = (0..generator.random.below(3)).map(|_| generator.condition(2)).collect();
        let filter = if filters.is_empty() { String::new() } else { format!(" WHERE {}", filters.iter().map(Condition::to_string).collect::<Vec<_>>().join(" AND ")) };
        let form = *generator.random.pick(&[Form::Rows, Form::Rows, Form::Rows, Form::Subquery, Form::Subquery, Form::Next, Form::Sorted, Form::Groups, Form::Limit, Form::Limit, Form::Qualify]);
        let guard = generator.condition(1);
        let sql = match form {
            Form::Rows => format!("SELECT row, {value}, {second} FROM t{filter}"),
            Form::Subquery => format!("SELECT row, CASE WHEN {guard} THEN u ELSE t END, v FROM (SELECT *, {value} AS u, {second} AS v FROM t) AS t{filter}"),
            Form::Next => format!("SELECT row, lead({value}) OVER (ORDER BY row), {second} FROM t{filter}"),
            Form::Sorted => format!("SELECT row, {value}, {second} FROM t{filter} ORDER BY 2, row"),
            Form::Groups => format!("SELECT count(*), {value} FROM t{filter} GROUP BY 2"),
            Form::Limit => format!("SELECT row, {value}, {second} FROM t{filter} ORDER BY row DESC LIMIT {RETURNED} OFFSET {SKIPPED}"),
            Form::Qualify => format!("SELECT row, {value}, {second} FROM t{filter} QUALIFY row_number() OVER (ORDER BY row DESC) BETWEEN {} AND {}", SKIPPED + 1, SKIPPED + RETURNED),
        };
        if count < 10 {
            println!("seed {seed}, {rows} rows: {sql}");
            println!("{NUMBERS:?}, {TEXTS:?}");
            (0..rows.min(40)).for_each(|row| println!("{row}: {:?} {:?}", numbers.each_ref().map(|values| values[row]), texts.each_ref().map(|values| values[row].as_deref())));
        }
        let _running = Running(format!("seed {seed}: {sql}"));
        let value = if form == Form::Subquery { Text::Case(Box::new(guard), Box::new(value), Box::new(Text::Column("t"))) } else { value };

        let has_limit = matches!(form, Form::Limit | Form::Qualify);
        let (mut passing, mut fails, mut may_fail) = (vec![], false, false);
        for row in 0..rows {
            let mut of = Row { numbers: numbers.each_ref().map(|values| values[row]), texts: texts.each_ref().map(|values| values[row].as_deref()), may_fail: false };
            let passes: Vec<Result<bool, Failed>> = filters.iter().flat_map(Condition::parts).map(|filter| of.is_true(filter)).collect();
            // It's up to us which condition comes first.
            may_fail |= passes.iter().any(Result::is_err) || std::mem::take(&mut of.may_fail);
            if passes.iter().any(|passes| matches!(passes, Ok(false))) {
                continue;
            }
            fails |= passes.iter().any(Result::is_err) && !has_limit;
            let values = if form == Form::Groups { (of.of_text(&value), Ok(None)) } else { (of.of_text(&value), of.of_text(&second)) };
            passing.push((row as i64, Row::both(values.0, values.1), of.may_fail));
        }
        if has_limit {
            // What happens in all other rows doesn't matter.
            passing = passing.into_iter().rev().skip(SKIPPED).take(RETURNED).collect();
        }
        let mut expected: Vec<(i64, [Option<String>; 2])> = vec![];
        for (row, values, row_may_fail) in passing {
            match values {
                Ok((value, second)) => expected.push((row, [value, second])),
                // Nobody needs the one of the first row.
                Err(Failed) => fails = true,
            }
            may_fail |= row_may_fail;
        }
        match form {
            Form::Next => {
                let next: Vec<Option<String>> = expected.iter().skip(1).map(|(_, [value, _])| value.clone()).chain([None]).collect();
                expected.iter_mut().zip(next).for_each(|((_, [value, _]), next)| *value = next);
            }
            Form::Groups => {
                let mut groups = BTreeMap::<Option<String>, i64>::new();
                expected.into_iter().for_each(|(_, [value, _])| *groups.entry(value).or_default() += 1);
                expected = groups.into_iter().map(|(value, count)| (count, [value, None])).collect();
            }
            _ => {}
        }
        expected.sort();
        let number = seed as usize % engines.len();
        engines[number].add("t", MemoryTable::new(columns));
        let start = Instant::now();
        let result = engines[number].query(&sql);
        if start.elapsed() > Duration::from_secs(1) {
            println!("seed {seed} takes {:?}, with {} characters", start.elapsed(), sql.len());
        }
        match result {
            // Conditions are repeated in the text that depends on them.
            Err(Error::Compiler(compiler::Error::TooLarge)) => too_large += 1,
            Err(Error::Compiler(error)) => {
                assert!(fails || may_fail, "seed {seed}: {sql} fails, although nothing that's needed does: {error}");
                failed += 1;
            }
            Err(error) => panic!("seed {seed}: {sql}: {error}"),
            Ok(result) => {
                // If only the first row fails, nobody may look at that.
                assert!(!fails || form == Form::Next, "seed {seed}: {sql} should fail");
                if fails {
                    continue;
                }
                let text = |value: Option<runtime::Value>| value.map(|value| value.to_string());
                let mut ours: Vec<(i64, [Option<String>; 2])> = result.rows.iter().map(|mut row| (text(row.next().unwrap()).unwrap().parse().unwrap(), [text(row.next().unwrap()), row.next().and_then(text)])).collect();
                ours.sort();
                assert!(ours == expected, "seed {seed}: {sql}\n{:?}, {} rows instead of {}", ours.iter().zip(&expected).find(|(ours, expected)| ours != expected), ours.len(), expected.len());
                returned += 1;
            }
        }
    }
    println!("{returned} queries returned something, {failed} failed, and {too_large} were too large");
    assert!(too_large < 5 + count / 50, "{too_large} were too large");
    assert!(count < 1000 || returned > failed / 3 && failed > returned / 10, "{returned} returned something, and {failed} failed");
}

/// An error only counts in rows of the result, and text is no exception.
#[test]
fn rows_that_a_limit_leaves_out() {
    const LARGEST: i64 = i64::MAX;
    let mut engine = engine();
    let columns = [("k", vec![1, 1, 2, 2, 3, 3]), ("x", vec![LARGEST, 5, 6, LARGEST, LARGEST, 7]), ("y", vec![9, 1, 2, 8, 7, 3])];
    let columns = columns.map(|(name, values)| (name.to_string(), MemoryColumn::int64(&values)));
    let words = ["a", "1", "2", "b", "c", "3"].map(|word| Some(word.to_string()));
    engine.add("t", MemoryTable::new(columns.into_iter().chain([("s".to_string(), MemoryColumn::text(&words))]).collect()));
    let rows = |sql: &str| -> Result<Vec<String>, Error> {
        let text = |value: Option<runtime::Value>| value.map_or("NULL".to_string(), |value| value.to_string());
        Ok(engine.query(sql)?.rows.iter().map(|row| row.map(text).collect::<Vec<_>>().join(" ")).collect())
    };
    for (sql, expected) in [
        ("SELECT 'n' || (x + 1), y FROM t ORDER BY y LIMIT 2", &["n6 1", "n7 2"][..]),
        ("SELECT y, 'n' || (x + 1), upper('n' || (x + 1)), s || '!', 5 FROM t ORDER BY y DESC LIMIT 1 OFFSET 3", &["3 n8 N8 3! 5"]),
        ("SELECT CAST(s AS INTEGER) || 'x' FROM t WHERE y < 9 ORDER BY y LIMIT 3", &["1x", "2x", "3x"]),
        // Nothing is sorted here, because all rows have the same key.
        ("SELECT x + 1 FROM t WHERE k = 1 ORDER BY k LIMIT 1 OFFSET 1", &["6"]),
        // The text of a key is there already.
        ("SELECT s || k AS a, s || k || (x + 1) FROM t ORDER BY a LIMIT 1", &["11 116"]),
        // Groups.
        ("SELECT k, 'n' || (max(x) + 1) FROM t WHERE y < 8 GROUP BY k ORDER BY min(y) LIMIT 2", &["1 n6", "2 n7"]),
        ("SELECT k, string_agg(s, '') || (sum(x) + 1) FROM t WHERE y < 7 GROUP BY k ORDER BY k LIMIT 2", &["1 16", "2 27"]),
        // Window functions, which may need the same text.
        ("SELECT 'n' || (x + 1), y FROM t QUALIFY row_number() OVER (PARTITION BY k ORDER BY y) = 1 ORDER BY y", &["n6 1", "n7 2", "n8 3"]),
        ("SELECT 'n' || (x + 1), rank() OVER (ORDER BY y) FROM t LIMIT 3", &["n6 1", "n7 2", "n8 3"]),
        ("SELECT s || k || (x + 1), max(s || k) OVER (), k + rank() OVER (ORDER BY y) AS r FROM t QUALIFY rank() OVER (ORDER BY y) = 2", &["227 c3 4"]),
        // Subqueries, also those with a limit for each row of the outer query.
        ("SELECT (SELECT 'n' || (x + 1) FROM t ORDER BY y LIMIT 1)", &["n6"]),
        ("SELECT count(*), max(a) FROM (SELECT 'n' || (x + 1) AS a FROM t ORDER BY y LIMIT 3) WHERE a <> 'n8'", &["2 n7"]),
        ("SELECT DISTINCT k, u.a FROM t, LATERAL (SELECT 'n' || (v.x + t.k) AS a FROM t AS v WHERE v.k = t.k ORDER BY v.y LIMIT 1) AS u ORDER BY k", &["1 n6", "2 n8", "3 n10"]),
        ("SELECT a.k, b.k, a.s || (b.x + 1) FROM t AS a JOIN t AS b ON a.y = b.y + 1 ORDER BY a.y LIMIT 2", &["2 1 26", "3 2 37"]),
    ] {
        match rows(sql) {
            Ok(rows) => assert_eq!(rows, expected, "{sql}"),
            Err(error) => panic!("{sql}: {error}"),
        }
    }
    // Here, all rows need it.
    for sql in [
        "SELECT 'n' || (x + 1) AS a FROM t ORDER BY a LIMIT 1",
        "SELECT DISTINCT 'n' || (x + 1), k FROM t ORDER BY k LIMIT 1",
        "SELECT k FROM t WHERE length('n' || (x + 1)) > 0 ORDER BY y LIMIT 1",
        "SELECT max('n' || (x + 1)) OVER () FROM t LIMIT 1",
        "SELECT 'n' || (x + 1) FROM t ORDER BY y LIMIT 4",
    ] {
        assert!(matches!(rows(sql), Err(Error::Compiler(_))), "{sql} should fail");
    }
    assert!(matches!(rows("SELECT 'a' || ((SELECT max(x) FROM t) + 1) ORDER BY 1 LIMIT 1"), Err(Error::Compiler(_))));
}

/// Text within other text gets the conditions around it, and some of these are within others.
#[test]
fn conditions_within_conditions() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("n".into(), MemoryColumn::int64(&[0])), ("x".into(), MemoryColumn::int64(&[5])), ("s".into(), MemoryColumn::text(&[Some("bad".to_string())]))]));
    for sql in [
        "SELECT CASE WHEN n = 7 THEN 'a' WHEN n = 5 AND s::INTEGER > 1 THEN 'b' ELSE replace(substring('', 2, x), s, 'c') END FROM t",
        "SELECT CASE WHEN n = 7 THEN 'a' WHEN n = 0 OR s::INTEGER > 1 THEN '' ELSE replace(substring('', 2, x), s, 'c') END FROM t",
    ] {
        let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(result.rows.iter().next().unwrap().next().unwrap().unwrap().to_string(), "", "{sql}");
    }
}

/// In a filter, null is as good as false, so nobody needs what comes after it.
#[test]
fn conditions_after_null() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("a".into(), MemoryColumn::nullable(Type::Int32, &[None, Some(3)])), ("b".into(), MemoryColumn::int64(&[i64::MAX, 1]))]));
    for (condition, count) in [
        ("a = 3 OR (a = 1 AND (b + 1)::TEXT LIKE '5%')", "1"),
        ("a = 3 OR (a = 1 AND length('n' || (b + 1)) > 5)", "1"),
        ("NOT (a = 1 OR (b + 1)::TEXT LIKE '5%')", "1"),
        ("a = 3 OR NOT (a = 1 OR (b + 1)::TEXT LIKE '5%')", "1"),
        ("a = 4 OR (a = 1 AND a = 2 AND (b + 1)::TEXT LIKE '5%' AND (b * 2)::TEXT LIKE '4%')", "0"),
        ("CASE WHEN a = 3 OR (a = 1 AND (b + 1)::TEXT LIKE '5%') THEN b = 1 ELSE a IS NULL END", "2"),
        ("(a = 1 AND (b + 1)::TEXT LIKE '5%') IS NOT TRUE", "2"),
        ("(a = 1 OR (b + 1)::TEXT LIKE '5%') IS FALSE", "1"),
    ] {
        let sql = format!("SELECT count(*) FROM t WHERE {condition}");
        let result = engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(result.rows.iter().next().unwrap().next().unwrap().unwrap().to_string(), count, "{sql}");
    }
    // As a value, it's false if the text doesn't match, so that has to be known.
    assert!(engine.query("SELECT a = 1 AND (b + 1)::TEXT LIKE '5%' FROM t").is_err());
}

/// A cast of a list fails if one of its values can't be converted, but only in rows that need the list.
#[test]
fn lists_that_are_not_needed() {
    let texts = |values: &[Option<&str>]| MemoryColumn::text(values);
    let columns = vec![
        ("n".into(), MemoryColumn::typed(Type::Int32, &[1, 2, 3, 4, 5])), ("m".into(), MemoryColumn::nullable(Type::Int32, &[Some(1), None, Some(3), Some(4), None])),
        // Rows 2 and 4 are wrong, one of them in only one of its values.
        ("l".into(), texts(&[Some("1,2"), Some("3,bad,4"), None, Some("bad"), Some("")])), ("s".into(), texts(&[Some("7"), Some("bad"), Some("8"), Some("no"), None])),
    ];
    let list = "CAST(string_to_array(l, ',') AS INTEGER[])";
    for mut engine in filtering_engines() {
        engine.add("t", MemoryTable::new(columns.clone()));
        let run = |sql: &str| engine.query(sql).map(|result| result.rows.iter().map(|mut row| row.next().unwrap().map_or("NULL".to_string(), |value| value.to_string())).collect::<Vec<_>>().join("; "));
        for (value, expected) in [
            (format!("CASE WHEN n % 2 = 1 THEN {list} END"), "[1, 2]; NULL; NULL; NULL; []"),
            (format!("CASE WHEN n = 2 OR n = 4 THEN [n] ELSE {list} END"), "[1, 2]; [2]; NULL; [4]; []"),
            (format!("CASE WHEN n = 2 THEN [2] WHEN n < 4 THEN {list} END"), "[1, 2]; [2]; NULL; NULL; NULL"),
            (format!("CASE WHEN n % 2 = 1 THEN CASE WHEN n > 1 THEN {list} ELSE [n + 5] END ELSE CAST([m] AS INTEGER[]) END"), "[6]; [NULL]; NULL; [4]; []"),
            ("CASE WHEN n % 2 = 1 THEN CAST([s, '1'] AS INTEGER[]) END".into(), "[7, 1]; NULL; [8, 1]; NULL; [NULL, 1]"),
            (format!("coalesce(CASE WHEN n % 2 = 0 THEN [n] END, {list})"), "[1, 2]; [2]; NULL; [4]; []"),
            (format!("n % 2 = 0 OR len({list}) = 2"), "true; true; NULL; true; false"),
            (format!("CASE WHEN n % 2 = 1 THEN array_to_string({list}, '-') ELSE s END"), "1-2; bad; NULL; no; "),
            // In the fifth row, `m` is null, so nobody needs the sum, which is too large.
            (format!("CASE WHEN n = 2 OR n = 4 THEN [n] ELSE CASE WHEN m < n AND n + 2147483643 > n THEN [0] ELSE {list} END END"), "[1, 2]; [2]; NULL; [4]; []"),
            (format!("CASE WHEN n = 2 OR n = 4 THEN [n] ELSE u END FROM (SELECT *, {list} AS u FROM t) AS"), "[1, 2]; [2]; NULL; [4]; []"),
            // The condition also has text that can fail, in the rows that don't need the list.
            (format!("CASE WHEN n % 2 = 1 THEN CASE WHEN CAST(s AS INTEGER) || 'x' <> '7x' THEN {list} ELSE [0] END END"), "[0]; NULL; NULL; NULL; [0]"),
        ] {
            let from = if value.ends_with(" AS") { "" } else { "FROM" };
            assert_eq!(run(&format!("SELECT {value} {from} t ORDER BY n")).unwrap_or_else(|error| panic!("{value}: {error}")), expected, "{value}");
        }
        for value in [list.to_string(), format!("CASE WHEN n > 1 THEN {list} END"), format!("coalesce({list}, [n])"), format!("n = 1 OR array_to_string({list}, '') = '7'")] {
            assert!(matches!(run(&format!("SELECT {value} FROM t")), Err(Error::Compiler(_))), "{value}");
            // Only rows that aren't there anymore.
            run(&format!("SELECT {value} FROM t WHERE n % 2 = 1")).unwrap_or_else(|error| panic!("{value}: {error}"));
        }
    }
}

/// Conditions around text that's put together are repeated in it, if that can fail. With many levels, that would be more than there's memory for, so it's an error.
#[test]
fn many_levels() {
    let mut engine = engine();
    let numbers = MemoryColumn::nullable(Type::Int32, &[Some(1), Some(7), None, Some(i32::MAX as i64), Some(40)]);
    engine.add("t", MemoryTable::new(vec![("x".into(), numbers), ("s".into(), MemoryColumn::text(&[Some("8a"), Some("a"), None, Some("b"), Some("41a")]))]));
    let level = |inner: String, level: usize| format!("CASE WHEN x = 2147483647 THEN 'too large' WHEN (x + 1) || 'a' = '{level}a' THEN 'level ' || (x + {level}) ELSE {inner} END");
    let forms: [(&str, &dyn Fn(usize) -> String, usize); 11] = [
        // Those with a number as the last one work up to there at least.
        ("CASE in ELSE", &|levels| (1..=levels).rev().fold("'none'".into(), level), 5),
        ("CASE in THEN", &|levels| (1..=levels).fold("'x is ' || (x + 1)".into(), |inner, level| format!("CASE WHEN x < 100 AND (x + {level}) || 'a' <> s THEN {inner} ELSE 'level {level}' END")), 5),
        ("many WHENs", &|levels| format!("CASE WHEN x = 2147483647 THEN 'too large' {} END", (1..=levels).map(|level| format!("WHEN (x + 1) || 'a' = '{level}a' THEN 'level ' || (x + {level}) ")).collect::<String>()), 5),
        ("many WHENs in concat", &|levels| format!("concat(CASE WHEN x = 2147483647 THEN 'too large' {} END, x)", (1..=levels).map(|level| format!("WHEN (x + 1) || 'a' = '{level}a' THEN 'level ' || (x + {level}) ")).collect::<String>()), 5),
        ("OR", &|levels| (1..=levels).fold("x > 100".into(), |or, level| format!("({or} OR (x + {level}) || 'a' = s)")), 5),
        ("AND", &|levels| (1..=levels).fold("x < 100".into(), |and, level| format!("({and} AND (x + {level}) || 'a' <> s)")), 5),
        // These don't put anything together in their conditions.
        ("results of a CASE", &|levels| format!("CASE {} ELSE 'none' END", (1..=levels).map(|level| format!("WHEN x = {level} THEN 'level ' || (x + {level}) ")).collect::<String>()), 100),
        ("nested results of a CASE", &|levels| format!("CASE {} END", (1..=levels).map(|level| format!("WHEN x = {level} THEN CASE WHEN length(s) > {level} THEN 'level ' || (x + {level}) ELSE s END ")).collect::<String>()), 100),
        ("other conditions", &|levels| (1..=levels).rev().fold("'none'".into(), |inner, level| format!("CASE WHEN x = {level} THEN 'level ' || (x + {level}) ELSE {inner} END")), 100),
        ("other text", &|levels| (1..=levels).rev().fold("'none'".into(), |inner, level| format!("CASE WHEN x || 'a' = '{level}a' THEN 'level ' || s ELSE {inner} END")), 100),
        ("IS TRUE", &|levels| (1..=levels).fold("x + 1 > length(s)".into(), |inner, _| format!("(({inner}) IS TRUE)")), 100),
    ];
    for (name, form, most) in forms {
        for levels in [2, 5, 10, 15, 25, 50, 100] {
            let sql = if name == "IS TRUE" { format!("SELECT {} FROM t WHERE x < 100", form(levels)) } else { format!("SELECT {} FROM t", form(levels)) };
            let start = Instant::now();
            let result = engine.query(&sql);
            println!("{name}, {levels} levels: {:?}{}", start.elapsed(), if result.is_ok() { "" } else { ", an error" });
            match result {
                Ok(result) => assert!(!result.rows.is_empty()),
                Err(Error::Compiler(compiler::Error::TooLarge)) if levels > most => {}
                Err(error) => panic!("{name}, {levels} levels: {error}"),
            }
            // It takes far less than that, but other tests run at the same time.
            assert!(start.elapsed() < Duration::from_secs(10), "{name}: {levels} levels take {:?}", start.elapsed());
        }
    }
}

/// The same goes for casts of lists, which can also be in the conditions of others.
#[test]
fn lists_in_conditions() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![
        ("x".into(), MemoryColumn::nullable(Type::Int32, &[Some(1), Some(2), None, Some(5)])), ("s".into(), MemoryColumn::text(&[Some("4"), Some("bad"), Some("7"), Some("3")])),
        ("l".into(), MemoryColumn::text(&[Some("1,2"), Some("3"), Some("4,5"), Some("6,bad")])),
    ]));
    let list = "CAST(string_to_array(l, ',') AS INTEGER[])";
    let text = format!("array_to_string(coalesce({list}, {list}), '-')");
    let other = format!("concat({text}, x)");
    let sql = format!(
        "SELECT CASE WHEN x < 2 THEN {other} ELSE CASE WHEN x IS NULL OR CAST(replace(s, 'bad', '8') AS INTEGER) = 8 THEN CASE WHEN {text} IS NOT DISTINCT FROM {other} THEN {text} ELSE 'x' || {other} END ELSE 'y' END END FROM t"
    );
    let start = Instant::now();
    let result = engine.query(&sql).unwrap();
    let texts: Vec<String> = result.rows.iter().map(|mut row| row.next().unwrap().unwrap().to_string()).collect();
    assert_eq!(texts, ["1-21", "x32", "4-5", "y"]);
    assert!(start.elapsed() < Duration::from_secs(5), "that takes {:?}", start.elapsed());
}

/// The sides of a `UNION ALL` take over the conditions of the queries around it. Text in one of them still only has to be there where those before it are true.
#[test]
fn conditions_over_a_union() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::int64(&(0..1000).collect::<Vec<_>>()))]));
    // Too large from 10 on.
    let union = format!("(SELECT x, 'n' || (x * {}) AS s FROM t UNION ALL SELECT x, 'n' || (x * 2) FROM t)", i64::MAX / 9);
    let run = |from: &str| engine.query(&format!("SELECT count(*) FROM {from}")).map(|result| cells(&result));
    let expected = run("t WHERE x < 9").unwrap();
    for from in [format!("{union} WHERE x < 5 AND s <> 'n4'"), format!("(SELECT * FROM {union} WHERE x < 5) WHERE s <> 'n4'"), format!("(SELECT * FROM {union} WHERE x < 5) WHERE x < 5 AND s <> 'n4'")] {
        assert_eq!(run(&from).unwrap(), expected, "{from}");
    }
    assert!(run(&format!("{union} WHERE s <> 'n4'")).is_err());
}
