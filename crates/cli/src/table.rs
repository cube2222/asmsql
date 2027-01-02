//! Results for people who look at a terminal:
//!
//! ```text
//!  status  │      n │         total
//!  VARCHAR │ BIGINT │ DECIMAL(38,2)
//! ─────────┼────────┼───────────────
//!  F       │ 729413 │  110186391.25
//!  NULL    │      2 │          3.50
//! 2 rows, 12.1 ms
//! ```
//!
//! Of long results, only the first and last rows are there, and nothing else of them becomes text. Of wide ones, long texts are cut, and if that isn't enough, columns in the middle are left out.

use crate::print::Unprinted;
use runtime::{QueryResult, ResultKind, Type, counted, grouped};
use std::{
    env,
    fmt::{self, Write as _},
    io::{self, IsTerminal, Write},
    ops::Range,
    time::Duration,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// How many rows there are before and after those that are left out.
const ENDS: usize = 20;

/// Of a column with texts, at least so much stays if all values are longer. Everything else, such as numbers and dates, is never cut.
const LEAST_TEXT: usize = 12;
/// The same for the names and types of columns.
const LEAST_HEADER: usize = 6;
/// A longer type doesn't make a column wider, because nobody needs all of `TIMESTAMP WITH TIME ZONE` in each query.
const USUAL_TYPE: usize = 13;

/// What's in front of a column and after it: two spaces, and the line to the next one.
const AROUND: usize = 3;

/// What a terminal is like.
pub struct Look {
    pub width: usize,
    pub has_colors: bool,
}

impl Look {
    /// The terminal that everything is printed to. `None` if it's something else, such as a file.
    pub fn of_output() -> Option<Look> {
        io::stdout().is_terminal().then(|| Look::of_terminal(libc::STDOUT_FILENO))
    }

    /// The same for errors and records.
    pub fn of_errors() -> Option<Look> {
        io::stderr().is_terminal().then(|| Look::of_terminal(libc::STDERR_FILENO))
    }

    fn of_terminal(number: i32) -> Look {
        let mut size = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
        let is_known = unsafe { libc::ioctl(number, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0;
        let is_set = |name: &str| env::var_os(name).is_some_and(|value| !value.is_empty());
        let has_colors = !is_set("NO_COLOR") && env::var_os("TERM").is_some_and(|terminal| terminal != "dumb");
        Look { width: if is_known { size.ws_col as usize } else { 80 }, has_colors }
    }

    /// Something that isn't a part of the values themselves. It's less bright than the usual color, because what gray looks like depends on the theme, and some of them make it invisible.
    pub fn gray(&self, text: &str) -> String {
        if self.has_colors && !text.is_empty() { format!("\x1b[2m{text}\x1b[22m") } else { text.into() }
    }

    /// Prints a result, and how long it took. With `timing`, also how long it took to compile.
    pub fn print(&self, out: &mut impl Write, result: &QueryResult, time: Duration, timing: bool) -> Result<(), Unprinted> {
        let all = result.rows.len();
        if result.kind == ResultKind::Lines {
            return result.rows.each_in(0..all, |row| Ok(writeln!(out, "{}", printable(&row[0].as_ref().map_or(String::new(), |line| line.to_string())))?));
        }
        // A line that says that a single row is missing would be as long as the row.
        let is_long = result.kind == ResultKind::Rows && all > 2 * ENDS + 1;
        let shown = if is_long { vec![0..ENDS, all - ENDS..all] } else { vec![0..all] };
        let columns = self.columns(result, &shown)?;
        let places = places(&columns, self.width);

        let line = |cell: &dyn Fn(&Column, usize, bool) -> String| {
            let last = places.len() - 1;
            places.iter().enumerate().map(|(at, place)| match place {
                Place::Column(number, width) => cell(&columns[*number], *width, at == last),
                Place::Others => self.gray("…"),
            }).collect::<Vec<_>>().join(" │ ")
        };
        writeln!(out, " {}", line(&|column, width, is_last| column.padded(&column.name, width, is_last, |name| name.into())))?;
        writeln!(out, " {}", line(&|column, width, is_last| column.padded(&column.ty, width, is_last, |ty| self.gray(ty))))?;
        let widths = places.iter().map(|place| if let Place::Column(_, width) = place { *width } else { 1 });
        writeln!(out, "{}", widths.map(|width| "─".repeat(width + 2)).collect::<Vec<_>>().join("┼"))?;
        for row in 0..shown.iter().map(Range::len).sum() {
            if is_long && row == ENDS {
                writeln!(out, " {}", self.gray(&format!("… {} more rows", grouped(all - 2 * ENDS))))?;
            }
            let cell = |column: &Column, width: usize, is_last: bool| match &column.values[row] {
                Some(value) => column.padded(value, width, is_last, |value| value.into()),
                None => column.padded(&Cell::new("NULL".into(), false), width, is_last, |null| self.gray(null)),
            };
            writeln!(out, " {}", line(&cell))?;
        }
        let rows = format!("{}, {}", counted(all, "row"), shown_time(time));
        let compiled = if timing { format!(", {}", result.compiled) } else { String::new() };
        let left_out = columns.len() - places.iter().filter(|place| matches!(place, Place::Column(..))).count();
        let more = if left_out > 0 { format!(", {left_out} of {} columns not shown", columns.len()) } else { String::new() };
        Ok(writeln!(out, "{}", self.gray(&(rows + &compiled + &more)))?)
    }

    fn columns(&self, result: &QueryResult, shown: &[Range<usize>]) -> Result<Vec<Column>, Unprinted> {
        let new = |(name, ty): (&String, Type)| Column { name: self.cell(name), ty: self.cell(ty.name()), values: vec![], is_number: is_number(ty), can_be_cut: can_be_cut(ty) };
        let mut columns: Vec<Column> = result.names.iter().zip(result.rows.column_types()).map(new).collect();
        for rows in shown {
            result.rows.each_in(rows.clone(), |row| {
                columns.iter_mut().zip(&row).for_each(|(column, value)| column.values.push(value.as_ref().map(|value| self.cell(value))));
                Ok::<(), Unprinted>(())
            })?;
        }
        Ok(columns)
    }

    fn cell(&self, value: impl fmt::Display) -> Cell {
        let mut start = Start { text: String::new(), left: self.width * CHARACTERS };
        // It only fails once it has enough.
        let is_whole = write!(start, "{value}").is_ok();
        Cell::new(printable(&start.text), !is_whole)
    }
}

/// So many characters are enough for one column of the terminal. Some take no room, such as accents.
const CHARACTERS: usize = 8;

/// The start of a value, which can have any length.
struct Start {
    text: String,
    /// How many more characters it takes.
    left: usize,
}

impl fmt::Write for Start {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = text.char_indices().nth(self.left).map_or(text.len(), |(end, _)| end);
        self.text.push_str(&text[..end]);
        self.left -= text[..end].chars().count();
        if end < text.len() { Err(fmt::Error) } else { Ok(()) }
    }
}

/// A text with everything that isn't a character of its own as people write it, such as `\n`. Names and values can come from files of others, and a terminal does what some of these say. It could hide
/// something, or type a command.
pub fn printable(text: &str) -> String {
    let mut printed = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' => printed.push_str("\\n"),
            '\r' => printed.push_str("\\r"),
            '\t' => printed.push_str("\\t"),
            // The others end a line, or change the direction of everything after them.
            _ if character.is_control() || matches!(character, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') => printed.extend(character.escape_unicode()),
            _ => printed.push(character),
        }
    }
    printed
}

/// The same for a text of our own with several lines, such as an error.
pub fn printable_lines(text: &str) -> String {
    text.split('\n').map(printable).collect::<Vec<_>>().join("\n")
}

fn is_number(ty: Type) -> bool {
    matches!(ty.without_small(), Type::Int32 | Type::Int64 | Type::UInt64 | Type::Decimal { .. } | Type::LargeDecimal { .. } | Type::Float32 | Type::Float64)
}

/// Whether the start of a value is worth something on its own.
fn can_be_cut(ty: Type) -> bool {
    matches!(ty, Type::Text | Type::Blob | Type::Json | Type::List(_) | Type::Struct(_) | Type::Map(_))
}

/// A text that can be printed, and how much room it takes.
struct Cell {
    text: String,
    width: usize,
    /// Whether it's only the start of something longer.
    is_start: bool,
}

impl Cell {
    fn new(text: String, is_start: bool) -> Cell {
        Cell { width: text.width(), text, is_start }
    }

    /// As much of it as fits, and how much room that takes.
    fn cut(&self, width: usize) -> (String, usize) {
        if self.width <= width && !self.is_start {
            return (self.text.clone(), self.width);
        }
        let (mut end, mut used) = (0, 0);
        for (at, part) in self.text.grapheme_indices(true) {
            if used + part.width() >= width {
                break;
            }
            (end, used) = (at + part.len(), used + part.width());
        }
        (format!("{}…", &self.text[..end]), used + 1)
    }
}

struct Column {
    name: Cell,
    ty: Cell,
    /// `None` for null.
    values: Vec<Option<Cell>>,
    is_number: bool,
    can_be_cut: bool,
}

impl Column {
    /// A cell with spaces around it. Numbers are on the right, so that their digits are below each other, and so are their points if they all have as many digits after it.
    fn padded(&self, cell: &Cell, width: usize, is_last: bool, with_color: impl Fn(&str) -> String) -> String {
        let (text, used) = cell.cut(width);
        let (text, spaces) = (with_color(&text), " ".repeat(width - used));
        match self.is_number {
            true => spaces + &text,
            // Whoever copies a line doesn't need spaces at its end.
            false if is_last => text,
            false => text + &spaces,
        }
    }

    /// The width without cutting anything, and the smallest one that still makes sense.
    fn widths(&self) -> [usize; 2] {
        let values = self.values.iter().map(|value| value.as_ref().map_or("NULL".len(), |value| value.width + value.is_start as usize)).max().unwrap_or(0);
        let header = self.name.width.max(self.ty.width.min(USUAL_TYPE));
        [values.max(header), if self.can_be_cut { values.min(LEAST_TEXT) } else { values }.max(header.min(LEAST_HEADER))]
    }
}

/// What's in a line, from left to right.
enum Place {
    /// The number of a column, and its width.
    Column(usize, usize),
    /// Columns that there's no room for.
    Others,
}

/// Decides which columns are shown in a terminal that's so wide, and how wide each of them is.
fn places(columns: &[Column], width: usize) -> Vec<Place> {
    let widths: Vec<[usize; 2]> = columns.iter().map(Column::widths).collect();
    // There's no line after the last one.
    let mut room = width + 1;
    let needed = |[_, least]: &[usize; 2]| least + AROUND;
    let (mut left, mut right) = (columns.len(), 0);
    if widths.iter().map(needed).sum::<usize>() > room {
        room = room.saturating_sub(1 + AROUND);
        (left, right) = (0, 0);
        let mut used = 0;
        // They come from both ends in turns, and the first one is always there.
        while left + right < columns.len() {
            let from_left = left <= right;
            used += needed(&widths[if from_left { left } else { columns.len() - 1 - right }]);
            if used > room && left > 0 {
                break;
            }
            if from_left { left += 1 } else { right += 1 }
        }
    }
    let shown: Vec<usize> = (0..left).chain(columns.len() - right..columns.len()).collect();
    // No column is wider than this, apart from those that can't be cut so much.
    let with_cap = |cap: usize| -> Vec<usize> { shown.iter().map(|number| widths[*number]).map(|[whole, least]| whole.min(cap.max(least))).collect() };
    let fits = |chosen: &[usize]| chosen.iter().map(|width| width + AROUND).sum::<usize>() <= room;
    let cap = (1..=width).rev().find(|cap| fits(&with_cap(*cap))).unwrap_or(1);
    let mut chosen = with_cap(cap);
    // There can be room for some of them to be a bit wider.
    for (at, number) in shown.iter().enumerate() {
        chosen[at] += 1;
        if chosen[at] > widths[*number][0] || !fits(&chosen) {
            chosen[at] -= 1;
        }
    }
    if let [only] = &mut chosen[..] {
        *only = (*only).min(room.saturating_sub(AROUND)).max(1);
    }
    let mut places: Vec<Place> = shown.into_iter().zip(chosen).map(|(number, width)| Place::Column(number, width)).collect();
    if left + right < columns.len() {
        places.insert(left, Place::Others);
    }
    places
}

fn shown_time(time: Duration) -> String {
    let ms = time.as_secs_f64() * 1000.0;
    if ms < 9.995 { format!("{ms:.2} ms") } else if ms < 999.5 { format!("{ms:.1} ms") } else { format!("{:.2} s", ms / 1000.0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use runtime::{Engine, MemoryColumn, MemoryTable, Options};

    fn engine() -> Engine {
        let mut engine = Engine::new(Options { threads: 2, ..Options::default() });
        let texts = [
            Some("plain"),
            None,
            Some("NULL"),
            Some("two\nlines\tand a tab"),
            // Clears the screen, and then the same with a single character.
            Some("\x1b[2J\x07\u{9b}2J"),
            Some("\u{202e}gnp.exe"),
            Some("北京市朝阳区"),
            Some("e\u{301}te\u{301} 👩‍👩‍👧 🇵🇱"),
        ];
        engine.add("texts", MemoryTable::new(vec![("n".into(), MemoryColumn::int64(&[1, 2, 3, 4, 5, 6, 7, 8])), ("s".into(), MemoryColumn::text(&texts))]));
        engine
    }

    fn shown(sql: &str, width: usize, has_colors: bool) -> String {
        let mut out = vec![];
        let result = engine().query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert!(Look { width, has_colors }.print(&mut out, &result, Duration::from_micros(12_340), false).is_ok());
        String::from_utf8(out).unwrap()
    }

    #[track_caller]
    fn check(sql: &str, width: usize, expected: &str) {
        let shown = shown(sql, width, false);
        assert!(shown == expected.strip_prefix('\n').unwrap(), "\n{sql}\n{shown}");
        // The last line isn't a part of the table.
        assert!(shown.lines().rev().skip(1).all(|line| line.width() <= width), "{shown}");
    }

    const ORDERS: &str = "SELECT * FROM (VALUES ('F', 729413, 110186391.25, DATE '2026-12-31', true), (NULL, 2, 3.5, NULL, false), ('O', NULL, NULL, DATE '2027-01-01', NULL)) AS t(status, n, total, \"last day\", ok)";

    #[test]
    fn whole_tables() {
        check(ORDERS, 80, "
 status  │       n │         total │ last day   │ ok
 VARCHAR │ INTEGER │ DECIMAL(11,2) │ DATE       │ BOOLEAN
─────────┼─────────┼───────────────┼────────────┼─────────
 F       │  729413 │  110186391.25 │ 2026-12-31 │ true
 NULL    │       2 │          3.50 │ NULL       │ false
 O       │    NULL │          NULL │ 2027-01-01 │ NULL
3 rows, 12.3 ms
");
        check("SELECT 1 AS a WHERE false", 80, "
       a
 INTEGER
─────────
0 rows, 12.3 ms
");
    }

    #[test]
    fn narrow_terminals() {
        // First, only texts, names and types get shorter.
        check("SELECT 'Some text that is quite long' AS long, 'and another one' AS \"another text\", 123456789 AS number", 50, "
 long               │ another text    │    number
 VARCHAR            │ VARCHAR         │   INTEGER
────────────────────┼─────────────────┼───────────
 Some text that is… │ and another one │ 123456789
1 row, 12.3 ms
");
        check(ORDERS, 54, "
 status │      n │        total │ last day   │ ok
 VARCH… │ INTEG… │ DECIMAL(11,… │ DATE       │ BOOLE…
────────┼────────┼──────────────┼────────────┼────────
 F      │ 729413 │ 110186391.25 │ 2026-12-31 │ true
 NULL   │      2 │         3.50 │ NULL       │ false
 O      │   NULL │         NULL │ 2027-01-01 │ NULL
3 rows, 12.3 ms
");
        // Then columns in the middle aren't there.
        check(ORDERS, 33, "
 status  │       n │ … │ ok
 VARCHAR │ INTEGER │ … │ BOOLEAN
─────────┼─────────┼───┼─────────
 F       │  729413 │ … │ true
 NULL    │       2 │ … │ false
 O       │    NULL │ … │ NULL
3 rows, 12.3 ms, 2 of 5 columns not shown
");
    }

    #[test]
    fn long_results() {
        for (sql, first, last) in [("SELECT x FROM generate_series(1, 100000) AS s(x)", 1, 100_000), ("SELECT x FROM generate_series(1, 100000) AS s(x) ORDER BY x DESC", 100_000, 1)] {
            let shown = shown(sql, 80, false);
            let lines: Vec<String> = shown.lines().map(|line| line.trim().into()).collect();
            let step = if first < last { 1 } else { -1 };
            let numbers = |start: i64| (0..20).map(|row| (start + step * row).to_string()).collect::<Vec<_>>();
            assert_eq!((&lines[3..23], &lines[24..44]), (&numbers(first)[..], &numbers(last - 19 * step)[..]), "{sql}");
            assert_eq!((&lines[23][..], &lines[44..]), ("… 99,960 more rows", &["100,000 rows, 12.3 ms".to_string()][..]), "{sql}");
        }
        // A single row doesn't have to be left out.
        assert_eq!([41, 42].map(|rows| shown(&format!("SELECT x FROM generate_series(1, {rows}) AS s(x)"), 80, false).lines().count()), [45, 45]);
        // All columns of a table are interesting, and a plan is a text of its own.
        let columns = (0..50).map(|number| format!("{number} AS c{number}")).collect::<Vec<_>>().join(", ");
        assert_eq!(shown(&format!("DESCRIBE SELECT {columns}"), 80, false).lines().count(), 54);
        let plan = shown(&format!("EXPLAIN SELECT {columns} FROM texts WHERE s = 'x'"), 40, false);
        assert!(plan.starts_with("scan texts") && plan.contains("where s = 'x'") && !plan.contains("12.3 ms"), "{plan}");
    }

    /// Nothing from a file gets to the terminal that isn't a character of its own, neither values nor names.
    #[test]
    fn control_characters() {
        check("SELECT * FROM texts", 80, "
      n │ s
 BIGINT │ VARCHAR
────────┼────────────────────────
      1 │ plain
      2 │ NULL
      3 │ NULL
      4 │ two\\nlines\\tand a tab
      5 │ \\u{1b}[2J\\u{7}\\u{9b}2J
      6 │ \\u{202e}gnp.exe
      7 │ 北京市朝阳区
      8 │ e\u{301}te\u{301} 👩‍👩‍👧 🇵🇱
8 rows, 12.3 ms
");
        for sql in ["SELECT 1 AS \"a\x1b[31m\nb\"", "SELECT {'\x1b]0;x\x07': [s]} AS a FROM texts", "EXPLAIN SELECT '\x1b[2J' AS a FROM texts WHERE s <> '\x07'"] {
            for width in [10, 30, 80] {
                let shown = shown(sql, width, false);
                assert!(shown.chars().all(|character| character == '\n' || !character.is_control()), "{shown:?}");
            }
        }
        assert_eq!(printable_lines("one\ntwo\x1b[2J"), "one\ntwo\\u{1b}[2J");
    }

    /// The text `NULL` isn't gray, and nothing has colors without a terminal for them.
    #[test]
    fn colors() {
        let rows = |has_colors: bool| shown("SELECT s FROM texts WHERE n IN (2, 3)", 80, has_colors).lines().map(String::from).collect::<Vec<_>>();
        assert_eq!(rows(true), [" s", " \x1b[2mVARCHAR\x1b[22m", "─────────", " \x1b[2mNULL\x1b[22m", " NULL", "\x1b[2m2 rows, 12.3 ms\x1b[22m"]);
        assert_eq!(rows(false)[3..5], [" NULL", " NULL"]);
    }

    /// Whatever the columns are, no line is longer than the terminal, and the lines between them are always in the same places.
    #[test]
    fn all_widths() {
        let kinds = ["repeat('ab', 50)", "'北京市朝阳区'", "12345678.25", "NULL", "[1, 2, 3]", "now()", "x"];
        let wide: Vec<String> = (0..30).map(|number| format!("{} AS c{}{number}", kinds[number % 7], "c".repeat(number))).collect();
        for count in [1, 2, 3, 7, 30] {
            let sql = format!("SELECT {} FROM generate_series(1, 3) AS s(x)", wide[..count].join(", "));
            for width in (1..200).step_by(3) {
                let shown = shown(&sql, width, false);
                let lines: Vec<&str> = shown.lines().take(6).collect();
                let places = |line: &str| line.char_indices().filter(|(_, character)| ['│', '┼'].contains(character)).map(|(at, _)| line[..at].width()).collect::<Vec<_>>();
                // The first column is always there, and a character can't be cut.
                if width >= 20 {
                    assert!(lines.iter().all(|line| line.width() <= width), "{width}\n{shown}");
                }
                assert!(lines.iter().all(|line| places(line) == places(lines[0])), "{width}\n{shown}");
            }
        }
    }

    #[test]
    fn times() {
        assert_eq!([0, 12, 9_990, 12_340, 999_400, 1_234_000, 75_000_000].map(|micros| shown_time(Duration::from_micros(micros))), ["0.00 ms", "0.01 ms", "9.99 ms", "12.3 ms", "999.4 ms", "1.23 s", "75.00 s"]);
    }
}
