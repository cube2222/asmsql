//! Conditions in paths, which only PostgreSQL has: `$.items[*] ? (@.price > 10 && @.name starts with "a").sku`. There, `@` is the value that it's about, and `$` the whole one.
//!
//! As in PostgreSQL, a condition can also be unknown, if it's about values of different types. And if there's an array where another value is needed, each of its values counts. So
//! `$.items ? (@.tags == "new")` finds all items that have this tag.
//!
//! This is the simple version. Most conditions also have a [kernel](super::truth).

use super::{Shape, Step, truth::{Check, Checks, Logic}, is_valid, parse::{parts, unescaped, values_at}, steps};
use crate::{Comparison, Regex};
use std::{
    cmp::Ordering,
    fmt,
    hash::{Hash, Hasher},
    sync::Arc,
};

/// The values for which a condition is true.
#[derive(Clone)]
pub struct Filter {
    /// As it's written.
    text: String,
    condition: Condition,
    /// Whether an array stands for its values. That's only not so for a condition that's a path of its own.
    pub of_items: bool,
    checks: Option<Arc<Checks>>,
}

impl PartialEq for Filter {
    fn eq(&self, other: &Filter) -> bool {
        self.text == other.text && self.of_items == other.of_items
    }
}

impl Eq for Filter {}

impl Hash for Filter {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.text.hash(state);
    }
}

impl fmt::Debug for Filter {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "? ({})", self.text)
    }
}

#[derive(Clone)]
enum Condition {
    All(Vec<Condition>),
    Any(Vec<Condition>),
    Not(Box<Condition>),
    IsUnknown(Box<Condition>),
    /// True if it is for any two of their values.
    Compare(Operand, Comparison, Operand),
    Exists(Operand),
    StartsWith(Operand, Vec<u8>),
    Matches(Operand, Box<Regex>),
}

#[derive(Clone)]
enum Operand {
    /// In JSON.
    Constant(Vec<u8>),
    /// `$` starts at the whole value, and `@` at the current one.
    Path { is_from_start: bool, steps: Vec<Step> },
}

/// Conditions can only be this deep.
const MOST_LEVELS: usize = 100;

impl Filter {
    /// Reads `(condition)` at the start of a text. Returns what comes after it as well.
    pub fn read(text: &str) -> Result<(Filter, &str), String> {
        let inner = text.trim_start().strip_prefix('(').ok_or("a condition has to be in parentheses, as in `? (@ > 1)`")?;
        let mut parser = Parser { rest: inner, level: 0 };
        let condition = parser.any()?;
        let text = inner[..inner.len() - parser.rest.len()].trim();
        parser.expect(")")?;
        Ok((Filter::new(text.into(), condition, true), parser.rest))
    }

    fn new(text: String, condition: Condition, of_items: bool) -> Filter {
        let mut all = vec![];
        let logic = condition.logic(of_items, &mut all);
        let checks = logic.map(|logic| Arc::new(Checks { all, logic }));
        Filter { text, condition, of_items, checks }
    }

    /// A condition on its own, such as `$.a > 5`, about the whole value.
    pub fn alone(text: &str) -> Result<Filter, String> {
        let mut parser = Parser { rest: text, level: 0 };
        let condition = parser.any()?;
        if !parser.rest.trim().is_empty() {
            return Err(format!("`{}` isn't a part of the condition", parser.rest.trim()));
        }
        Ok(Filter::new(text.trim().into(), condition, false))
    }

    /// What a kernel needs to know about it. `None` if there's only the simple version.
    pub fn checks(&self) -> Option<&Arc<Checks>> {
        self.checks.as_ref()
    }

    /// As it's written.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether it's true for a value, given the whole one. `None` if that's unknown.
    pub fn is_true(&self, all: &[u8], value: &[u8]) -> Option<bool> {
        self.condition.is_true(all, value)
    }

    /// Whether it needs the value where the whole path starts. For a condition on its own, `$` is just the value that it's about.
    pub fn is_about_start(&self) -> bool {
        self.of_items && self.condition.is_about_start()
    }
}

impl Condition {
    /// `None` if it's unknown.
    fn is_true(&self, all: &[u8], value: &[u8]) -> Option<bool> {
        match self {
            Condition::All(conditions) => together(conditions.iter().map(|condition| condition.is_true(all, value)), false),
            Condition::Any(conditions) => together(conditions.iter().map(|condition| condition.is_true(all, value)), true),
            Condition::Not(condition) => condition.is_true(all, value).map(|is_true| !is_true),
            Condition::IsUnknown(condition) => Some(condition.is_true(all, value).is_none()),
            Condition::Compare(left, op, right) => {
                let (left, right) = (left.values(all, value), right.values(all, value));
                together(left.iter().flat_map(|left| right.iter().map(|right| compare(left, *op, right))), true)
            }
            Condition::Exists(path) => Some(!path.found(all, value).is_empty()),
            Condition::StartsWith(path, start) => together(path.values(all, value).iter().map(|value| Some(text(value)?.starts_with(start))), true),
            Condition::Matches(path, regex) => together(path.values(all, value).iter().map(|value| Some(regex.apply(&text(value)?) != 0)), true),
        }
    }

    /// The same for a [kernel](super::truth), and all checks that it needs. `None` if only the simple version can do it.
    fn logic(&self, of_items: bool, checks: &mut Vec<(Vec<Step>, Check)>) -> Option<Logic> {
        let mut check = |path: &Operand, check: Option<Check>| {
            let Operand::Path { is_from_start, steps } = path else { return None };
            // For the values of an array, `$` is another value.
            if *is_from_start && of_items || checks.len() == Checks::MOST || !steps.iter().all(|step| matches!(step, Step::Key(_))) {
                return None;
            }
            checks.push((steps.clone(), check?));
            Some(Logic::Check(checks.len() - 1))
        };
        Some(match self {
            Condition::All(parts) => Logic::All(parts.iter().map(|part| part.logic(of_items, checks)).collect::<Option<_>>()?),
            Condition::Any(parts) => Logic::Any(parts.iter().map(|part| part.logic(of_items, checks)).collect::<Option<_>>()?),
            Condition::Not(part) => Logic::Not(part.logic(of_items, checks)?.into()),
            Condition::IsUnknown(part) => Logic::IsUnknown(part.logic(of_items, checks)?.into()),
            Condition::Compare(path, op, Operand::Constant(constant)) => check(path, Check::compare(*op, constant, text))?,
            Condition::Compare(Operand::Constant(constant), op, path) => check(path, Check::compare(op.swapped(), constant, text))?,
            Condition::Compare(..) => return None,
            Condition::Exists(path) => check(path, Some(Check::Exists))?,
            Condition::StartsWith(path, start) => check(path, Check::starts_with(start))?,
            // Each regular expression has a kernel of its own, for whole texts.
            Condition::Matches(..) => return None,
        })
    }

    fn is_about_start(&self) -> bool {
        let is_start = |path: &Operand| match path {
            Operand::Path { is_from_start, steps } => *is_from_start || steps.iter().any(Step::is_about_start),
            Operand::Constant(_) => false,
        };
        match self {
            Condition::All(conditions) | Condition::Any(conditions) => conditions.iter().any(Condition::is_about_start),
            Condition::Not(condition) | Condition::IsUnknown(condition) => condition.is_about_start(),
            Condition::Compare(left, _, right) => is_start(left) || is_start(right),
            Condition::Exists(path) | Condition::StartsWith(path, _) | Condition::Matches(path, _) => is_start(path),
        }
    }
}

/// `decisive` if any of them is, and otherwise unknown if any of them is.
fn together(conditions: impl Iterator<Item = Option<bool>>, decisive: bool) -> Option<bool> {
    let mut result = Some(!decisive);
    for condition in conditions {
        match condition {
            Some(is_true) if is_true == decisive => return Some(decisive),
            Some(_) => {}
            None => result = None,
        }
    }
    result
}

impl Operand {
    fn found<'a>(&'a self, all: &'a [u8], value: &'a [u8]) -> Vec<&'a [u8]> {
        match self {
            Operand::Constant(value) => vec![value],
            Operand::Path { is_from_start, steps } => {
                let mut values = vec![if *is_from_start { all } else { value }];
                for step in steps {
                    // A key is one of each value in an array.
                    if let Step::Key(_) = step {
                        values = items(values);
                    }
                    values = values.into_iter().flat_map(|value| values_at(all, value, std::slice::from_ref(step))).collect();
                }
                values
            }
        }
    }

    /// For comparing them, where the values of an array count.
    fn values<'a>(&'a self, all: &'a [u8], value: &'a [u8]) -> Vec<&'a [u8]> {
        items(self.found(all, value))
    }
}

fn items(values: Vec<&[u8]>) -> Vec<&[u8]> {
    values.into_iter().flat_map(|value| if value[0] == b'[' { parts(value, Shape::Array).into_iter().map(|(_, value)| value).collect() } else { vec![value] }).collect()
}

/// What a string stands for.
fn text(value: &[u8]) -> Option<Vec<u8>> {
    (value[0] == b'"').then(|| unescaped(&value[1..value.len() - 1]))
}

fn compare(left: &[u8], op: Comparison, right: &[u8]) -> Option<bool> {
    let number = |value: &[u8]| str::from_utf8(value).ok().map(|text| (text.parse::<i128>().ok(), text.parse::<f64>().unwrap_or(f64::NAN)));
    let order = match (left[0], right[0]) {
        // Null is only the same as itself.
        (b'n', b'n') => Ordering::Equal,
        (b'n', _) | (_, b'n') => return Some(op == Comparison::Ne),
        (b't' | b'f', b't' | b'f') => (left == b"true").cmp(&(right == b"true")),
        (b'"', b'"') => text(left).cmp(&text(right)),
        (b'-' | b'0'..=b'9', b'-' | b'0'..=b'9') => match (number(left)?, number(right)?) {
            ((Some(left), _), (Some(right), _)) => left.cmp(&right),
            ((_, left), (_, right)) => left.partial_cmp(&right)?,
        },
        _ => return None,
    };
    Some(op.holds(order as i64, 0))
}

struct Parser<'a> {
    rest: &'a str,
    level: usize,
}

impl<'a> Parser<'a> {
    fn take(&mut self, sign: &str) -> bool {
        let Some(rest) = self.rest.trim_start().strip_prefix(sign) else { return false };
        self.rest = rest;
        true
    }

    /// The same for a word, which can't go on.
    fn take_word(&mut self, word: &str) -> bool {
        let before = self.rest;
        if self.take(word) && !self.rest.starts_with(is_in_name) {
            return true;
        }
        self.rest = before;
        false
    }

    fn expect(&mut self, sign: &str) -> Result<(), String> {
        if self.take(sign) { Ok(()) } else { Err(format!("`{sign}` is missing before `{}`", self.rest.trim())) }
    }

    fn any(&mut self) -> Result<Condition, String> {
        self.level += 1;
        if self.level > MOST_LEVELS {
            return Err(format!("its condition is more than {MOST_LEVELS} levels deep"));
        }
        let mut conditions = vec![self.all()?];
        while self.take("||") {
            conditions.push(self.all()?);
        }
        self.level -= 1;
        Ok(if conditions.len() == 1 { conditions.remove(0) } else { Condition::Any(conditions) })
    }

    fn all(&mut self) -> Result<Condition, String> {
        let mut conditions = vec![self.one()?];
        while self.take("&&") {
            conditions.push(self.one()?);
        }
        Ok(if conditions.len() == 1 { conditions.remove(0) } else { Condition::All(conditions) })
    }

    fn one(&mut self) -> Result<Condition, String> {
        if self.take("!") {
            let condition = self.in_parentheses()?.ok_or("what comes after `!` has to be in parentheses")?;
            return Ok(Condition::Not(condition.into()));
        }
        if let Some(condition) = self.in_parentheses()? {
            let is_unknown = self.take_word("is") && (self.take_word("unknown") || return Err("only `unknown` can be after `is`".into()));
            return Ok(if is_unknown { Condition::IsUnknown(condition.into()) } else { condition });
        }
        let left = self.operand()?;
        if self.take_word("starts") {
            if !self.take_word("with") {
                return Err("`with` is missing after `starts`".into());
            }
            return Ok(Condition::StartsWith(left, self.string()?));
        }
        if self.take_word("like_regex") {
            let pattern = String::from_utf8(self.string()?).expect("it's a part of a text");
            let options = if self.take_word("flag") { String::from_utf8(self.string()?).expect("as above") } else { String::new() };
            return Ok(Condition::Matches(left, Regex::matches(&pattern, &options).map_err(|reason| format!("`{pattern}` isn't a regular expression: {reason}"))?.into()));
        }
        let ops = [("==", Comparison::Eq), ("!=", Comparison::Ne), ("<>", Comparison::Ne), ("<=", Comparison::Le), (">=", Comparison::Ge), ("<", Comparison::Lt), (">", Comparison::Gt)];
        let Some((_, op)) = ops.into_iter().find(|(sign, _)| self.take(sign)) else { return Err(format!("there's no comparison before `{}`", self.rest.trim())) };
        Ok(Condition::Compare(left, op, self.operand()?))
    }

    /// `(@ > 1)` or `exists(@.a)`, if it's one of these.
    fn in_parentheses(&mut self) -> Result<Option<Condition>, String> {
        let condition = if self.take("(") {
            self.any()?
        } else if self.take_word("exists") {
            self.expect("(")?;
            Condition::Exists(self.operand()?)
        } else {
            return Ok(None);
        };
        self.expect(")")?;
        Ok(Some(condition))
    }

    fn operand(&mut self) -> Result<Operand, String> {
        for (sign, is_from_start) in [("@", false), ("$", true)] {
            if self.take(sign) {
                let (steps, rest) = steps(self.rest, true)?;
                self.rest = rest;
                return Ok(Operand::Path { is_from_start, steps });
            }
        }
        self.constant().map(|value| Operand::Constant(value.into()))
    }

    /// A value in JSON, as it's written.
    fn constant(&mut self) -> Result<&'a str, String> {
        let text = self.rest.trim_start();
        let end = if text.starts_with('"') {
            let mut is_escaped = true;
            let end = text.find(|char| {
                let is_end = char == '"' && !is_escaped;
                is_escaped = char == '\\' && !is_escaped;
                is_end
            });
            end.ok_or("a string has no closing quote")? + 1
        } else {
            text.find(|char: char| !is_in_name(char) && !matches!(char, '-' | '+' | '.')).unwrap_or(text.len())
        };
        let (value, rest) = text.split_at(end);
        if !is_valid(value.as_bytes()) {
            return Err(format!("`{}` is neither a path nor a constant", if value.is_empty() { text } else { value }));
        }
        self.rest = rest;
        Ok(value)
    }

    fn string(&mut self) -> Result<Vec<u8>, String> {
        let value = self.constant()?;
        text(value.as_bytes()).ok_or_else(|| format!("`{value}` isn't a string"))
    }
}

/// Whether a key can have this without quotes.
pub fn is_in_name(char: char) -> bool {
    char.is_alphanumeric() || char == '_' || char == '$'
}

#[cfg(test)]
mod tests {
    use super::{super::{Form, Found, JsonFunction, path}, *};

    /// All of these are the same in PostgreSQL.
    #[test]
    fn conditions() {
        let value = r#"{"items": [{"n": 1, "s": "abc", "tags": ["x", "y"]}, {"n": 20, "s": "b\u0061r", "tags": []}, {"n": null, "s": 5}, {"n": 2.5}], "most": 10, "k": {"n": 7}}"#;
        for (condition, found) in [
            ("$.items[*] ? (@.n > 1).n", "20 2.5"),
            ("$.items[*]?(@.n>1&&@.n<20).n", "2.5"),
            ("$.items ? (@.n >= 1).n", "1 20 2.5"),
            ("$.items[*] ? (@.n == null || @.n == 1).n", "1 null"),
            ("$.items[*].n ? (@ != 1)", "20 null 2.5"),
            ("$.items[*].n ? (!(@ > 2))", "1 null"),
            ("$.items[*] ? (!(@.n > 2)).n", "1 null"),
            ("$.items[*] ? (@.n > $.most).n", "20"),
            ("$.items[*] ? (@.s starts with \"ba\").n", "20"),
            ("$.items[*] ? (@.s like_regex \"^A\" flag \"i\").n", "1"),
            ("$.items[*] ? (@.tags == \"y\").n", "1"),
            ("$.items[*] ? (exists(@.tags)).n", "1 20"),
            ("$.items[*] ? (!exists(@.tags[*])).n", "20 null 2.5"),
            ("$.items[*] ? ((@.s > 1) is unknown).n", "1 20"),
            ("$.items[*] ? (@.s == 5).n", "null"),
            ("$.items[*] ? (10 < @.n).n", "20"),
            ("$.k ? (@.n == 7)", "{\"n\": 7}"),
            ("$.k ? (@.n == 7) ? (@.n > 7)", ""),
            ("$.items[*] ? (@.tags[*] ? (@ == \"x\") == \"x\").n", "1"),
            ("$.items[*] ? (@.n == 1 || @.n == 20 && @.s == \"no\").n", "1"),
            ("$.items[*] ? ((@.n == 1 || @.n == 20) && @.s == \"bar\").n", "20"),
            ("$ ? (@.most > 5).k.n", "7"),
            ("$.items[last].n", "2.5"),
            ("$.items[last - 2].n", "20"),
        ] {
            let function = JsonFunction { path: path(condition).unwrap_or_else(|error| panic!("{condition}: {error}")).into(), form: Form::Json };
            let texts: Vec<String> = if function.has_several() {
                let Found::Text(list) = function.apply(value.as_bytes()) else { panic!("{condition}: there's no list") };
                crate::lists::List::new(crate::Type::Json, &list).iter().map(|item| if let Some(crate::lists::Item::Bytes(bytes)) = item { String::from_utf8(bytes.into()).unwrap() } else { panic!("there's a null") }).collect()
            } else {
                match function.apply(value.as_bytes()) {
                    Found::Text(text) => vec![String::from_utf8(text).unwrap()],
                    other => panic!("{condition}: {other:?}"),
                }
            };
            assert_eq!(texts.join(" "), found, "{condition}");
        }
        for (text, reason) in [
            ("$ ? @ > 1", "has to be in parentheses"),
            ("$ ? (@ > )", "neither a path nor a constant"),
            ("$ ? (@)", "no comparison"),
            ("$ ? (@ > 1", "`)` is missing"),
            ("$ ? (@.a + 1 > 2)", "no comparison"),
            ("$ ? (@.a.size() > 2)", "methods"),
            ("$ ? (@ like_regex \"(\")", "isn't a regular expression"),
            ("$ ? (@ == \"a)", "no closing quote"),
        ] {
            let error = path(text).expect_err(text);
            assert!(error.contains(reason), "{text}: {error}");
        }
        assert!(path(&format!("$ ? ({}@ > 1{})", "(".repeat(200), ")".repeat(200))).is_err());
        assert_eq!(Filter::alone("$.a > 5").map(|filter| filter.is_true(b"{\"a\": [1, 7]}", b"{\"a\": [1, 7]}")), Ok(Some(true)));
        assert!(Filter::alone("$.a > 5 $").is_err());
    }
}
