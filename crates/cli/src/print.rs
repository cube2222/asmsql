//! Prints results, records and errors: as tables for people who look at a terminal, and with tabs in between for everything else.

use crate::table::{Look, printable, printable_lines};
use runtime::{Entry, Error, QueryResult, ResultKind, in_ms, lines_of_record};
use std::{
    io::{self, BufWriter, Write},
    time::{Duration, Instant},
};

/// Nobody likes to read longer lines than that, apart from tables.
pub const WIDEST: usize = 100;

/// Prints the results of a script.
pub struct Printer {
    /// Whether it also says how long it took to compile.
    timing: bool,
    /// When the current statement has started.
    start: Instant,
    is_first: bool,
    /// Whether the end of a result is missing, because it couldn't be read anymore.
    pub is_broken: bool,
}

impl Printer {
    pub fn new(timing: bool) -> Printer {
        Printer { timing, start: Instant::now(), is_first: true, is_broken: false }
    }

    pub fn print(&mut self, result: &QueryResult) {
        let total = self.start.elapsed();
        let mut out = BufWriter::new(io::stdout().lock());
        // There's an empty line between two results.
        let between = if self.is_first { Ok(()) } else { writeln!(out).map_err(Unprinted::from) };
        // People change the size of their terminal.
        let look = Look::of_output();
        let printed = between.and_then(|()| match &look {
            Some(look) => look.print(&mut out, result, total, self.timing),
            None => print_values(&mut out, result),
        });
        if let Err(Unprinted::Broken(error)) = printed.and_then(|()| Ok(out.flush()?)) {
            eprintln!("error: {}", printable_lines(&error.to_string()));
            self.is_broken = true;
        }
        print_record(&result.record);
        // A table has that in its last line.
        if self.timing && (look.is_none() || result.kind == ResultKind::Lines) {
            // More digits for short ones, which other programs may add up.
            let time = if total < Duration::from_millis(10) { format!("{:.2} ms", total.as_secs_f64() * 1000.0) } else { in_ms(total) };
            eprintln!("total {time}, {}", result.compiled);
        }
        (self.start, self.is_first) = (Instant::now(), false);
    }
}

/// How a statement ran, if that was recorded.
pub fn print_record(record: &[Entry]) {
    if record.is_empty() {
        return;
    }
    let look = Look::of_errors();
    for line in lines_of_record(record, look.as_ref().map_or(WIDEST, |look| look.width.min(WIDEST))) {
        let text = printable(&line.text);
        eprintln!("{}", look.as_ref().filter(|_| line.is_detail).map_or(text.clone(), |look| look.gray(&text)));
    }
}

/// An error, which can have names and values from a file, and what helps against it.
pub fn print_error(error: &Error, can_spill: bool) {
    eprintln!("error: {}", printable_lines(&error.to_string()));
    match error {
        Error::QueryMemory(_) if !can_spill => eprintln!("hint: use --spill DIR to spill to disk, or raise the limit with --query-memory MB"),
        Error::QueryMemory(_) | Error::MustFit { .. } => eprintln!("hint: raise the limit with --query-memory MB"),
        Error::DiskLimit(_) => eprintln!("hint: raise the limit with --spill-limit MB"),
        _ => {}
    }
}

/// Why not all of a result is in the output.
pub enum Unprinted {
    /// Whoever reads the output may stop early.
    Closed,
    /// Some of it was on disk, and can't be read anymore.
    Broken(runtime::Error),
}

impl From<io::Error> for Unprinted {
    fn from(_: io::Error) -> Self {
        Unprinted::Closed
    }
}

impl From<runtime::Error> for Unprinted {
    fn from(error: runtime::Error) -> Self {
        Unprinted::Broken(error)
    }
}

/// For other programs: all values as they are, with tabs in between.
fn print_values(out: &mut impl Write, result: &QueryResult) -> Result<(), Unprinted> {
    writeln!(out, "{}", result.names.join("\t"))?;
    result.rows.in_parts(|rows| {
        for row in rows.iter() {
            for (i, value) in row.enumerate() {
                let tab = if i == 0 { "" } else { "\t" };
                match value {
                    Some(value) => write!(out, "{tab}{value}")?,
                    None => write!(out, "{tab}NULL")?,
                }
            }
            writeln!(out)?;
        }
        Ok(())
    })
}
