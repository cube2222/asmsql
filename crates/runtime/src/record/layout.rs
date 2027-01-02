//! A record for people:
//!
//! ```text
//!    step                                     rows      time     start
//!    plan                                             7.2 ms    0.0 ms
//! 1  scan customer → probe nation → build    3,615    4.3 ms   11.0 ms
//!      2/2 row groups, 3/8 columns, 0.8 MB
//! 2  sort                                        3    0.3 ms   47.9 ms
//! ```
//!
//! If there are several parts, each has a heading.

use super::{Entry, EntryKind};
use extension::{grouped, in_ms, width_of, wrapped};

/// A line of it.
pub struct Line {
    pub text: String,
    /// Whether it's less important than the others.
    pub is_detail: bool,
}

/// Between two columns.
const GAP: &str = "   ";

/// The lines of a record, which are at most so wide.
pub fn lines(entries: &[Entry], width: usize) -> Vec<Line> {
    let has_parts = entries.iter().filter(|entry| matches!(entry.kind, EntryKind::Part { .. })).count() > 1;
    let is_step = |entry: &&Entry| matches!(entry.kind, EntryKind::Step { .. });
    let for_numbers = entries.iter().filter(is_step).count().to_string().len() + 2;
    let values = |entry: &Entry| [entry.rows.map_or(String::new(), grouped), in_ms(entry.time), in_ms(entry.start)];
    let widths = entries.iter().map(values).fold(["rows", "time", "start"].map(str::len), |widest, values| [0, 1, 2].map(|column| widest[column].max(width_of(&values[column]))));
    let in_columns = |values: [String; 3]| values.iter().zip(widths).map(|(value, width)| format!("{GAP}{value:>width$}")).collect::<String>();
    let room = width.saturating_sub(for_numbers + widths.iter().sum::<usize>() + 3 * GAP.len());
    // Its first line has the values, and the others continue it.
    let names: Vec<Vec<String>> = entries.iter().map(|entry| in_steps(&entry.kind.to_string().replace('\n', " "), room)).collect();
    let for_names = names.iter().flatten().map(|name| width_of(name)).max().unwrap_or(0);
    let padded = |name: &str| format!("{name}{}", " ".repeat(for_names - width_of(name)));
    let line = |text: String, is_detail: bool| Line { text: text.trim_end().into(), is_detail };
    let mut lines = vec![line(format!("{}{}{}", " ".repeat(for_numbers), padded("step"), in_columns(["rows", "time", "start"].map(String::from))), true)];
    let mut number = 0;
    for (entry, name) in entries.iter().zip(&names) {
        let mut in_front = " ".repeat(for_numbers);
        match entry.kind {
            EntryKind::Part { .. } if !has_parts => continue,
            EntryKind::Part { .. } => lines.push(line(String::new(), false)),
            EntryKind::Step { .. } => {
                number += 1;
                in_front = format!("{number:<for_numbers$}");
            }
            EntryKind::Between(_) => {}
        }
        for (position, name) in name.iter().enumerate() {
            let text = if position == 0 { format!("{in_front}{}{}", padded(name), in_columns(values(entry))) } else { format!("{}{name}", " ".repeat(for_numbers)) };
            lines.push(line(text, false));
        }
        for detail in &entry.details {
            let wrapped = wrapped(&detail.to_string().replace('\n', " "), width.saturating_sub(for_numbers + 4));
            lines.extend(wrapped.into_iter().enumerate().map(|(position, text)| line(format!("{}{text}", " ".repeat(for_numbers + if position == 0 { 2 } else { 4 })), true)));
        }
    }
    lines
}

/// The name of a step in several lines, if it's too long. These start with an arrow.
fn in_steps(name: &str, room: usize) -> Vec<String> {
    let mut lines: Vec<String> = vec![];
    for (number, step) in name.split(" → ").enumerate() {
        match lines.last_mut() {
            Some(last) if width_of(last) + 3 + width_of(step) <= room => *last += &format!(" → {step}"),
            _ => lines.push(if number == 0 { step.into() } else { format!("  → {step}") }),
        }
    }
    // Names of files can have any length.
    lines.into_iter().flat_map(|line| {
        let indentation = line.len() - line.trim_start().len();
        wrapped(&line, room).into_iter().enumerate().map(move |(number, text)| if number == 0 { text } else { format!("{}{text}", " ".repeat(indentation + 2)) })
    }).collect()
}
