//! What's known about a script while somebody still types it: whether it's complete, which tables it names so far, and what could come at the cursor. The parser only takes whole statements, so all
//! of this only looks at the words.

use super::{script::as_written, statement::{QueryDialect, tokenized, with_syntax}};
use sqlparser::{
    ast::{self, Ident, SelectItem, SetExpr},
    keywords::{Keyword, RESERVED_FOR_COLUMN_ALIAS, RESERVED_FOR_TABLE_ALIAS},
    tokenizer::{Location, Token, TokenWithSpan, Tokenizer, TokenizerError, Word},
};
use std::ops::Range;

mod words;
pub use words::{FUNCTIONS, KEYWORDS, TABLE_FUNCTIONS};

/// A statement at some point while somebody types it.
#[derive(Debug, PartialEq)]
pub struct Typed {
    pub place: Place,
    /// The tables of the statement, without one that the cursor is in.
    pub tables: Vec<NamedTable>,
    /// Names that the statement gives to something, such as `WITH a AS (...)` and `sum(x) AS b`.
    pub names: Vec<String>,
}

/// What the cursor is at the end of.
#[derive(Debug, PartialEq)]
pub enum Place {
    /// A text, which could be a path. It starts after the quote.
    Text { start: usize, text: String },
    /// The name of a table, or the place for one.
    Table { start: usize, word: String },
    /// Any other word, or the place for one. `before` has the names in front of it, as in `orders.price`. If it's in quotes, it starts with the one in front.
    Word { start: usize, before: Vec<String>, word: String },
    /// A comment, for example.
    Other,
}

/// A table in `FROM` and the like.
#[derive(Clone, Debug, PartialEq)]
pub struct NamedTable {
    /// As it was written, without its alias: `'hits_*.parquet'`, `orders`, or `read_csv('x.txt', delim = ';')`.
    pub written: String,
    /// What columns can have in front of them, in any case.
    pub names: Vec<String>,
}

/// Whether nothing is missing at the end, so that it can run: the last statement ends with a semicolon, or there's none.
pub fn is_complete(sql: &str) -> bool {
    match tokens(sql) {
        Ok(tokens) => tokens.last().is_none_or(|(token, _)| *token == Token::SemiColon),
        Err(error) => !is_open(&error),
    }
}

/// Whether the error is about a text, a name in quotes or a comment that doesn't end.
fn is_open(error: &TokenizerError) -> bool {
    error.message.starts_with("Unterminated") || error.message.contains("EOF")
}

/// Everything but blanks and comments, and where it is.
fn tokens(sql: &str) -> Result<Vec<(Token, Range<usize>)>, TokenizerError> {
    let lines: Vec<&str> = sql.split_inclusive('\n').collect();
    let mut starts = vec![0];
    lines.iter().for_each(|line| starts.push(starts[starts.len() - 1] + line.len()));
    // Columns are counted in characters.
    let place = |Location { line, column }: Location| {
        let (line, column) = (line as usize - 1, column as usize - 1);
        starts[line] + lines.get(line).map_or(0, |text| text.char_indices().nth(column).map_or(text.len(), |(at, _)| at))
    };
    let all = Tokenizer::new(&QueryDialect, sql).tokenize_with_location()?;
    let is_something = |token: &TokenWithSpan| !matches!(token.token, Token::Whitespace(_));
    Ok(all.into_iter().filter(is_something).map(|TokenWithSpan { token, span }| (token, place(span.start)..place(span.end))).collect())
}

/// The statement that the cursor is in.
pub fn typed(sql: &str, cursor: usize) -> Typed {
    let (before, after) = sql.split_at(cursor);
    let is_in_word = |c: char| c.is_alphanumeric() || c == '_';
    // Without quotes, a path only works if it's simple, but the tab key can add them.
    let is_in_path = |c: char| is_in_word(c) || "/.-*?~".contains(c);
    let in_quotes = |quote: char| {
        // With the quote that's missing, it's the last one of all.
        let (token, range) = tokens(&format!("{before}{quote}")).ok()?.pop()?;
        (range.end > before.len()).then_some((token, range.start))
    };
    let (mut statement, place, tail);
    if tokens(before).is_ok() {
        if tokens(&format!("{before} x")).is_ok_and(|tokens| tokens.last().is_none_or(|(_, range)| range.end <= before.len())) {
            return Typed { place: Place::Other, tables: vec![], names: vec![] };
        }
        let start = before.trim_end_matches(is_in_path).len();
        statement = Scan::of_start(&before[..start]);
        if statement.expects_table {
            (place, tail) = (Place::Table { start, word: before[start..].into() }, after.trim_start_matches(is_in_path));
        } else {
            let start = before.trim_end_matches(is_in_word).len();
            statement = Scan::of_start(&before[..start]);
            (place, tail) = (Place::Word { start, before: names_at_end(&before[..start]), word: before[start..].into() }, after.trim_start_matches(is_in_word));
        }
    } else if let Some((Token::SingleQuotedString(text), start)) = in_quotes('\'') {
        statement = Scan::of_start(&before[..start]);
        (place, tail) = (Place::Text { start: start + 1, text }, after.split_once('\'').map_or("", |(_, tail)| tail));
    } else if let Some((Token::Word(word), start)) = in_quotes('"') {
        statement = Scan::of_start(&before[..start]);
        place = if statement.expects_table { Place::Table { start, word: word.value } } else { Place::Word { start, before: names_at_end(&before[..start]), word: word.value } };
        tail = after.split_once('"').map_or("", |(_, tail)| tail);
    } else {
        return Typed { place: Place::Other, tables: vec![], names: vec![] };
    }
    statement.expects_table = false;
    if let Ok(tokens) = tokens(tail) {
        statement.add(tail, tokens.split(|(token, _)| *token == Token::SemiColon).next().unwrap_or_default());
    }
    Typed { place, tables: statement.tables, names: statement.names }
}

/// The names before a point at the end, as in `orders.` or `a."b c".`
fn names_at_end(sql: &str) -> Vec<String> {
    let all = tokens(sql).unwrap_or_default();
    let (mut rest, mut names) = (&all[..], vec![]);
    while let [others @ .., (Token::Word(name), _), (Token::Period, _)] = rest {
        names.insert(0, name.value.clone());
        rest = others;
    }
    names
}

/// The name of a table or view as a query has to write it, which is in quotes for some.
pub fn table_as_written(name: &str) -> String {
    as_written(name, true)
}

/// The same for a column. Other words are free here, such as `left` for tables and `year` for columns.
pub fn column_as_written(name: &str) -> String {
    let is_column = || {
        let Ok(SetExpr::Select(select)) = tokenized(&format!("SELECT {name}")).and_then(with_syntax).map(|query| *query.body) else { return false };
        matches!(&select.projection[..], [SelectItem::UnnamedExpr(ast::Expr::Identifier(_))])
    };
    let is_simple = match tokens(name).as_deref() {
        Ok([(Token::Word(word), range)]) if word.quote_style.is_none() && range.len() == name.len() => word.keyword == Keyword::NoKeyword || !RESERVED_FOR_COLUMN_ALIAS.contains(&word.keyword) && is_column(),
        _ => false,
    };
    if is_simple { name.into() } else { Ident::with_quote('"', name).to_string() }
}

/// Goes through the words of a statement.
#[derive(Default)]
struct Scan {
    tables: Vec<NamedTable>,
    names: Vec<String>,
    /// Whether the next word is the name of a table.
    expects_table: bool,
    /// Whether another table can come after a comma.
    in_from: bool,
    /// The same outside of each open bracket.
    outside: Vec<bool>,
}

impl Scan {
    /// The last statement of a script, up to where it ends.
    fn of_start(sql: &str) -> Scan {
        let mut scan = Scan::default();
        let tokens = tokens(sql).unwrap_or_default();
        scan.add(sql, tokens.rsplit(|(token, _)| *token == Token::SemiColon).next().unwrap_or_default());
        scan
    }

    fn add(&mut self, sql: &str, mut tokens: &[(Token, Range<usize>)]) {
        while let [(token, range), rest @ ..] = tokens {
            tokens = rest;
            match token {
                Token::LParen => {
                    self.outside.push(self.in_from);
                    self.in_from = self.expects_table;
                }
                Token::RParen => {
                    self.in_from = self.outside.pop().unwrap_or(false);
                    self.expects_table = false;
                }
                Token::Comma => self.expects_table = self.in_from,
                Token::Word(word) if word.quote_style.is_none() && self.keyword(word) => {}
                Token::Word(word) if word.keyword == Keyword::AS => match rest {
                    [(Token::Word(name), _), ..] if name.quote_style.is_some() || name.keyword == Keyword::NoKeyword => self.names.push(name.value.clone()),
                    _ => {}
                },
                Token::Word(_) | Token::SingleQuotedString(_) if self.expects_table => {
                    self.expects_table = false;
                    tokens = self.table(sql, token, range.clone(), rest);
                }
                Token::Word(word) => {
                    // `WITH a AS (...)`
                    if let [(Token::Word(next), _), (Token::LParen, _), ..] = rest && next.keyword == Keyword::AS {
                        self.names.push(word.value.clone());
                    }
                }
                _ => {}
            }
        }
    }

    /// What a word says about those after it, if it does.
    fn keyword(&mut self, word: &Word) -> bool {
        match word.keyword {
            Keyword::FROM | Keyword::JOIN => (self.expects_table, self.in_from) = (true, true),
            Keyword::DESCRIBE | Keyword::TABLE | Keyword::VIEW | Keyword::COPY | Keyword::PIVOT | Keyword::UNPIVOT => self.expects_table = true,
            Keyword::SELECT | Keyword::VALUES | Keyword::WITH | Keyword::WHERE | Keyword::GROUP | Keyword::HAVING | Keyword::QUALIFY | Keyword::WINDOW | Keyword::ORDER | Keyword::LIMIT | Keyword::UNION | Keyword::INTERSECT | Keyword::EXCEPT => {
                (self.expects_table, self.in_from) = (false, false)
            }
            Keyword::LATERAL | Keyword::ONLY | Keyword::IF | Keyword::NOT | Keyword::EXISTS if self.expects_table => {}
            _ if word.value.eq_ignore_ascii_case("summarize") => self.expects_table = true,
            _ => return false,
        }
        true
    }

    /// Adds the table that starts with this token, and returns what comes after it.
    fn table<'a>(&mut self, sql: &str, first: &Token, mut range: Range<usize>, mut rest: &'a [(Token, Range<usize>)]) -> &'a [(Token, Range<usize>)] {
        let mut name = match first {
            Token::Word(word) => word.value.clone(),
            Token::SingleQuotedString(path) => path.clone(),
            _ => unreachable!("tables only start with these"),
        };
        while let [(Token::Period, _), (Token::Word(part), end), others @ ..] = rest {
            name = format!("{name}.{}", part.value);
            (range.end, rest) = (end.end, others);
        }
        if let [(Token::LParen, _), ..] = rest {
            let mut depth = 0;
            let end = rest.iter().position(|(token, _)| {
                depth += match token { Token::LParen => 1, Token::RParen => -1, _ => 0 };
                depth == 0
            });
            // Otherwise, somebody is typing in it.
            let Some(end) = end else { return rest };
            (range.end, rest) = (rest[end].1.end, &rest[end + 1..]);
        }
        let written = sql[range].to_string();
        // See `TableName::is`.
        let file = name.rsplit('/').next().and_then(|file| file.split('.').next()).unwrap_or_default().to_string();
        let mut names = if file == name { vec![name] } else { vec![name, file] };
        let has_as = matches!(rest, [(Token::Word(word), _), ..] if word.keyword == Keyword::AS);
        let after = if has_as { &rest[1..] } else { rest };
        if let [(Token::Word(alias), _), others @ ..] = after && (alias.quote_style.is_some() || !RESERVED_FOR_TABLE_ALIAS.contains(&alias.keyword)) {
            (names, rest) = (vec![alias.value.clone()], others);
        }
        self.tables.push(NamedTable { written, names });
        rest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_scripts() {
        for complete in ["", " \n", "-- SELECT 1", "/* x */", "SELECT 1;", "SELECT 1; -- x\n", "SELECT ';';\n", "SELECT 1;\nSELECT \"a;b\", $$;$$; /* ; */", "SELECT 'it''s';"] {
            assert!(is_complete(complete), "{complete}");
        }
        for open in ["SELECT 1", "SELECT 1; SELECT 2", "SELECT 1 -- ;", "SELECT ';", "SELECT 'a;\n", "SELECT \";", "SELECT 1; /* ;", "SELECT $$;", "SELECT E'a;", "SELECT 'it'';", "SELECT 1 /* ; */"] {
            assert!(!is_complete(open), "{open}");
        }
    }

    #[test]
    fn names_of_columns() {
        for (name, expected) in [("a", "a"), ("WatchID", "WatchID"), ("é_1", "é_1"), ("year", "year"), ("total price", "\"total price\""), ("order", "\"order\""), ("null", "\"null\""), ("current_date", "\"current_date\""), ("1a", "\"1a\""), ("a.b", "\"a.b\""), ("a\"b", "\"a\"\"b\""), ("", "\"\"")] {
            assert_eq!(column_as_written(name), expected);
        }
    }

    /// The `|` is where the cursor is.
    fn at(sql: &str) -> Typed {
        let cursor = sql.find('|').unwrap();
        typed(&sql.replacen('|', "", 1), cursor)
    }

    #[test]
    fn places() {
        let text = |start, text: &str| Place::Text { start, text: text.into() };
        let table = |start, word: &str| Place::Table { start, word: word.into() };
        let word = |start, before: &[&str], word: &str| Place::Word { start, before: before.iter().map(|name| name.to_string()).collect(), word: word.into() };
        for (sql, place) in [
            ("|", word(0, &[], "")),
            ("sel|", word(0, &[], "sel")),
            ("SELECT |", word(7, &[], "")),
            ("SELECT a.|", word(9, &["a"], "")),
            ("SELECT é.\"b c\" . pri|ce FROM x", word(18, &["é", "b c"], "pri")),
            ("SELECT \"a b|", word(7, &[], "a b")),
            ("SELECT x.\"a b|\" FROM x", word(9, &["x"], "a b")),
            ("SELECT * FROM |", table(14, "")),
            ("SELECT * FROM or|", table(14, "or")),
            ("SELECT * FROM a, b JOIN (c|", table(25, "c")),
            ("SELECT * FROM data/or|", table(14, "data/or")),
            ("SELECT * FROM orders.par|", table(14, "orders.par")),
            ("SELECT * FROM \"a b|", table(14, "a b")),
            ("SELECT * FROM a WHERE b/c|", word(24, &[], "c")),
            ("SELECT * FROM a, |", table(17, "")),
            ("SELECT * FROM a |", word(16, &[], "")),
            ("SELECT * FROM a WHERE x IN (1, |", word(31, &[], "")),
            ("SELECT * FROM a ORDER BY b, |", word(28, &[], "")),
            ("SELECT * FROM (|", table(15, "")),
            ("SELECT * FROM (SELECT |", word(22, &[], "")),
            ("SELECT * FROM a JOIN b ON f(x, |", word(31, &[], "")),
            ("SELECT * FROM a JOIN b ON x = y, |", table(33, "")),
            ("DESCRIBE o|", table(9, "o")),
            ("SELECT 1; DESCRIBE |", table(19, "")),
            ("DROP VIEW IF EXISTS |", table(20, "")),
            ("SELECT * FROM 'hits/a|", text(15, "hits/a")),
            ("SELECT * FROM 'hits/a|b.csv' WHERE x = 'y'", text(15, "hits/a")),
            ("SELECT 'it''s |", text(8, "it's ")),
            ("SELECT * FROM read_csv('x|", text(24, "x")),
            ("SELECT * FROM 'a.csv'|", word(21, &[], "")),
            ("SELECT 1 -- x|", Place::Other),
            ("SELECT 1 /* x|", Place::Other),
            ("SELECT 1 -- x\n|", word(14, &[], "")),
        ] {
            assert_eq!(at(sql).place, place, "{sql}");
        }
    }

    #[test]
    fn named_tables() {
        for (sql, expected) in [
            ("SELECT | FROM 'x/hits.parquet'", "'x/hits.parquet'=x/hits.parquet,hits"),
            ("SELECT | FROM 'ż.csv' AS h WHERE h.a = 'b.csv'", "'ż.csv'=h"),
            ("SELECT | FROM orders.parquet o, a, (b CROSS JOIN c) LEFT JOIN d ON a.x = b.x LIMIT 5", "orders.parquet=o a=a b=b c=c d=d"),
            ("SELECT * FROM a JOIN \"b c\" x USING (y) WHERE |", "a=a \"b c\"=x"),
            // What's at the cursor isn't complete.
            ("SELECT * FROM a, b|", "a=a"),
            ("SELECT * FROM a, 'b|.csv' x JOIN c", "a=a c=c"),
            ("SELECT * FROM a, 'b.csv'|", "a=a 'b.csv'=b.csv,b"),
            ("SELECT * FROM read_csv('x.txt', delim = ';') AS t WHERE |", "read_csv('x.txt', delim = ';')=t"),
            ("SELECT * FROM read_csv('x.txt', |", ""),
            ("SELECT | FROM (SELECT x FROM a WHERE y) s, lateral b", "a=a b=b"),
            ("FROM a SELECT b, c|", "a=a"),
            ("SELECT 1 FROM x; SELECT | FROM y; SELECT 1 FROM z", "y=y"),
            ("SELECT | FROM shop.public.orders", "shop.public.orders=shop.public.orders,shop"),
            ("DESCRIBE a; |", ""),
            ("SELECT | FROM a WHERE b = 'never ends", ""),
        ] {
            let shown: Vec<String> = at(sql).tables.into_iter().map(|NamedTable { written, names }| format!("{written}={}", names.join(","))).collect();
            assert_eq!(shown.join(" "), expected, "{sql}");
        }
        assert_eq!(at("WITH a AS (SELECT 1 AS b), c AS (SELECT 2) SELECT CAST(x AS INTEGER) AS \"d e\" FROM a AS f ORDER BY |").names, ["a", "b", "c", "d e"]);
    }
}
