//! Regular expressions that are only known while a query runs, because each row has its own.

use super::{Goal, Options, Regex, Which, parse, parts, program::Program, run::Interpreter, similar, without_ends};
use crate::{Error, Type};
use std::fmt;

/// What to do with the matches of a pattern that comes with each row.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CalculatedRegex {
    kind: Kind,
    options: Options,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Matches,
    /// The same for a pattern of `SIMILAR TO`.
    IsSimilar { escape: Option<char> },
    Extract { group: usize },
    /// What takes the place of a match comes with each row as well.
    Replace,
}

/// These have the same options as in [`Regex`].
impl CalculatedRegex {
    /// `regexp_matches`
    pub fn matches(options: &str) -> Result<CalculatedRegex, String> {
        Ok(CalculatedRegex { kind: Kind::Matches, options: Options::new(options, false)? })
    }

    /// `SIMILAR TO`. See [`similar`] for its patterns.
    pub fn similar(escape: Option<char>) -> CalculatedRegex {
        CalculatedRegex { kind: Kind::IsSimilar { escape }, options: Options::default() }
    }

    /// `regexp_extract`
    pub fn extract(group: usize, options: &str) -> Result<CalculatedRegex, String> {
        Ok(CalculatedRegex { kind: Kind::Extract { group }, options: Options::new(options, false)? })
    }

    /// `regexp_replace`
    pub fn replace(options: &str) -> Result<CalculatedRegex, String> {
        Ok(CalculatedRegex { kind: Kind::Replace, options: Options::new(options, true)? })
    }

    /// How many texts a row has: the one to search, the pattern, and maybe the replacement.
    pub fn texts(self) -> usize {
        if self.kind == Kind::Replace { 3 } else { 2 }
    }

    pub fn ty(self) -> Type {
        if let Kind::Matches | Kind::IsSimilar { .. } = self.kind { Type::Boolean } else { Type::Text }
    }

    /// The same as if these were constants. `others` has the pattern, and the replacement if there's one. Fails if the pattern is broken.
    pub fn regex(self, others: &[&[u8]]) -> Result<Regex, String> {
        let (pattern, node, goal) = self.parsed(others)?;
        Regex::new(&pattern, &node, goal)
    }

    /// The same, but only for running it as it is. That's far less work.
    pub fn interpreter(self, others: &[&[u8]]) -> Result<Interpreter, String> {
        let (_, node, goal) = self.parsed(others)?;
        let program = Program::new(&node, &goal.groups()).ok_or("it's too large")?;
        Ok(Interpreter::new(program, goal))
    }

    fn parsed(self, others: &[&[u8]]) -> Result<(String, super::Node, Goal), String> {
        let text = |number: usize| String::from_utf8_lossy(others[number]);
        let mut pattern = text(0).into_owned();
        if let Kind::IsSimilar { escape } = self.kind {
            pattern = similar::to_regex(&pattern, escape)?;
        }
        let (node, groups) = parse(&pattern, self.options)?;
        let goal = match self.kind {
            Kind::Matches | Kind::IsSimilar { .. } => return Ok((pattern, without_ends(node), Goal::Matches)),
            Kind::Extract { group } if group > groups => return Err(format!("it doesn't have {group} groups")),
            Kind::Extract { group } => Goal::Extract { group },
            Kind::Replace => Goal::Replace { with: parts(&text(1), groups)?, which: if self.options.all { Which::All } else { Which::First } },
        };
        Ok((pattern, node, goal))
    }

    /// Why a row has no result.
    pub fn error(pattern: &[u8], reason: &str) -> Error {
        Error::NoResult(format!("the regular expression `{}` isn't valid: {reason}", String::from_utf8_lossy(pattern)))
    }
}

impl fmt::Debug for CalculatedRegex {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:?}({:?})", self.kind, self.options)
    }
}
