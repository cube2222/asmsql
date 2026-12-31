//! Patterns of `LIKE` and `ILIKE`.

use super::case::with_cases;
use std::{collections::BTreeMap, fmt, iter::once, sync::LazyLock};

/// The parts of a pattern between each `%`. The first one has to be at the start of a string, and the last one at its
/// end. Both can be empty, but the others aren't. Without any `%`, there is only one, which has to be all of the string.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Pattern {
    pub parts: Vec<Vec<Symbol>>,
}

/// Stands for a single character.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum Symbol {
    /// `_`
    Any,
    /// The bytes of the character, and with `ILIKE` also of others that only differ in their case. The shortest ones come
    /// first.
    One(Vec<Vec<u8>>),
}

impl Pattern {
    /// After `escape`, a character stands for itself. So does `escape` at the end.
    pub fn new(pattern: &str, escape: Option<char>, ignores_case: bool) -> Pattern {
        let mut parts: Vec<Vec<Symbol>> = vec![vec![]];
        let mut chars = pattern.chars();
        while let Some(char) = chars.next() {
            let symbol = match char {
                _ if Some(char) == escape => Symbol::new(chars.next().unwrap_or(char), ignores_case),
                '%' => {
                    parts.push(vec![]);
                    continue;
                }
                '_' => Symbol::Any,
                _ => Symbol::new(char, ignores_case),
            };
            parts.last_mut().unwrap().push(symbol);
        }
        // Several `%` in a row are the same as one.
        let last = parts.len() - 1;
        let is_needed = |(number, part): &(usize, Vec<Symbol>)| !part.is_empty() || [0, last].contains(number);
        Pattern { parts: parts.into_iter().enumerate().filter(is_needed).map(|(_, part)| part).collect() }
    }

    /// The only string that matches, if there is just one.
    pub fn only(&self) -> Option<Vec<u8>> {
        let [part] = &self.parts[..] else { return None };
        let start = start(part);
        (start.1 == part.len()).then_some(start.0)
    }

    /// What's between each `%`, if there's nothing else in it that stands for several characters.
    pub fn texts(&self) -> Option<Vec<Vec<u8>>> {
        let text = |part: &Vec<Symbol>| Some(start(part)).filter(|(_, symbols)| *symbols == part.len()).map(|(text, _)| text);
        self.parts.iter().map(text).collect()
    }

    /// All strings that match start with this. Also returns whether all that do match.
    pub fn prefix(&self) -> (Vec<u8>, bool) {
        let (bytes, symbols) = start(&self.parts[0]);
        (bytes, symbols == self.parts[0].len() && self.parts.len() == 2 && self.parts[1].is_empty())
    }

    pub fn matches_all(&self) -> bool {
        self.parts.len() > 1 && self.parts.iter().all(|part| part.is_empty())
    }

    /// About how it's written, without escaping anything. If upper and lower case are the same, it's in lower case.
    pub fn to_text(&self) -> String {
        let symbol = |symbol: &Symbol| match symbol {
            Symbol::Any => "_".into(),
            Symbol::One(cases) => String::from_utf8_lossy(&cases[0]).into_owned(),
        };
        self.parts.iter().map(|part| part.iter().map(symbol).collect::<String>()).collect::<Vec<_>>().join("%")
    }

    /// A simple version, for tests.
    pub fn matches(&self, text: &[u8]) -> bool {
        // All places where the rest of the pattern could start.
        let mut places = vec![0];
        for (number, part) in self.parts.iter().enumerate() {
            if number > 0 {
                places = places.first().map_or(vec![], |first| (*first..=text.len()).collect());
            }
            for symbol in part {
                let after = |at: usize| match symbol {
                    Symbol::Any if at == text.len() => vec![],
                    Symbol::Any => vec![(at + 1..text.len()).find(|at| !is_continuation(text[*at])).unwrap_or(text.len())],
                    Symbol::One(cases) => cases.iter().filter(|bytes| text[at..].starts_with(bytes)).map(|bytes| at + bytes.len()).collect(),
                };
                places = places.into_iter().flat_map(after).collect();
                places.sort();
                places.dedup();
            }
        }
        places.contains(&text.len())
    }
}

/// The bytes that a part starts with, and how many symbols they are.
fn start(part: &[Symbol]) -> (Vec<u8>, usize) {
    let only = |symbol: &Symbol| if let Symbol::One(cases) = symbol && let [bytes] = &cases[..] { Some(bytes.clone()) } else { None };
    let characters: Vec<Vec<u8>> = part.iter().map_while(only).collect();
    (characters.concat(), characters.len())
}

/// Whether a byte isn't the first one of its character in UTF-8.
pub fn is_continuation(byte: u8) -> bool {
    byte & 0xc0 == 0x80
}

impl Symbol {
    fn new(char: char, ignores_case: bool) -> Symbol {
        let mut cases = if ignores_case { cases(char) } else { vec![char] };
        cases.sort_by_key(|char| (char.len_utf8(), *char));
        Symbol::One(cases.into_iter().map(|char| char.to_string().into_bytes()).collect())
    }
}

/// Whether others only differ from it in their case.
pub fn has_cases(char: char) -> bool {
    cases(char).len() > 1
}

/// As in DuckDB, characters only differ in their case if they have the same lowercase character.
fn cases(char: char) -> Vec<char> {
    let lower = lower(char);
    if lower.is_ascii() {
        // Kelvin, and the Turkish capital letter with a dot.
        let other = match lower {
            'k' => Some('\u{212a}'),
            'i' => Some('\u{130}'),
            _ => None,
        };
        return if lower.is_ascii_lowercase() { [lower, lower.to_ascii_uppercase()].into_iter().chain(other).collect() } else { vec![lower] };
    }
    static OTHERS: LazyLock<BTreeMap<char, Vec<char>>> = LazyLock::new(|| {
        let mut others: BTreeMap<char, Vec<char>> = BTreeMap::new();
        for upper in with_cases().filter(|char| !char.is_ascii()) {
            let lower = self::lower(upper);
            if lower != upper {
                others.entry(lower).or_default().push(upper);
            }
        }
        others
    });
    once(lower).chain(OTHERS.get(&lower).into_iter().flatten().copied()).collect()
}

/// The lowercase of a single character, which is always one as well.
pub fn lower(char: char) -> char {
    char.to_lowercase().next().expect("every character has one")
}

impl fmt::Debug for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let symbol = |symbol: &Symbol| match symbol {
            Symbol::Any => "_".to_string(),
            Symbol::One(cases) => cases.iter().map(|bytes| String::from_utf8_lossy(bytes)).collect::<Vec<_>>().join("|"),
        };
        let parts: Vec<String> = self.parts.iter().map(|part| part.iter().map(symbol).collect::<Vec<_>>().join(" ")).collect();
        write!(f, "{}", parts.join(" % "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cases_of_all_characters() {
        let mut same: BTreeMap<char, Vec<char>> = BTreeMap::new();
        ('\0'..=char::MAX).for_each(|char| same.entry(lower(char)).or_default().push(char));
        for (lower, mut same) in same.into_iter().filter(|(_, same)| same.len() > 1 || same[0].is_ascii()) {
            for char in same.clone() {
                let mut cases = cases(char);
                cases.sort();
                same.sort();
                assert_eq!(cases, same, "{lower:?}");
            }
        }
    }

    #[test]
    fn simple_version() {
        let matches = |text: &str, pattern: &str| Pattern::new(pattern, Some('\\'), false).matches(text.as_bytes());
        for (text, pattern) in [("", ""), ("", "%"), ("abc", "a%c"), ("abc", "%%%"), ("aé€", "___"), ("a%b", "a\\%b"), ("a\\", "a\\"), ("abab", "%ab"), ("xaay", "%a%a%")] {
            assert!(matches(text, pattern), "{text} {pattern}");
        }
        for (text, pattern) in [("", "_"), ("abc", "a%b"), ("aé", "___"), ("acb", "a\\%b"), ("ab", "%_%_%_%"), ("ab", "ab%b"), ("xay", "%a%a%"), ("a", "")] {
            assert!(!matches(text, pattern), "{text} {pattern}");
        }
        let ignoring_case = |text: &str, pattern: &str| Pattern::new(pattern, None, true).matches(text.as_bytes());
        assert!(ignoring_case("KİA Æß", "kia æẞ") && ignoring_case("Å", "å") && !ignoring_case("ς", "Σ") && !ignoring_case("ſ", "s"));
    }
}
