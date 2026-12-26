//! Runs a query over files:
//!
//! ```sh
//! sqlasm "SELECT sum(v), count(*) FROM 'ints.parquet' WHERE a < 500000"
//! ```

use runtime::{Engine, Options, QueryResult, allow_many_files, use_large_regions};
use std::{
    io::{self, BufWriter, Write},
    process::ExitCode,
    time::Instant,
};

const USAGE: &str = "usage: sqlasm [--timing] [--record] [--query-memory <megabytes>] [--sample <rows>] <query>

Tables are paths of files, such as 'hits.parquet', 'hits_*.parquet' or 's3://bucket/hits/*.parquet'. For S3,
it uses the same settings as AWS's own tools. Besides Parquet, it reads JSON with an object in each line
('.json', '.jsonl', '.ndjson'), and values with commas, semicolons, bars or tabs in between ('.csv', '.tsv').
The first 1000 rows of these say which columns there are, and what their types are, unless there's another number.
Groups, sorting, joins and the result may take half of the machine's memory, unless there's another limit.
With --record, it says what it decided while the query ran.";

fn main() -> ExitCode {
    use_large_regions();
    allow_many_files();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let timing = args.iter().position(|a| a == "--timing").map(|i| args.remove(i)).is_some();
    let mut options = Options::default();
    if let Some(megabytes) = take_number(&mut args, "--query-memory") {
        options.query_memory = megabytes << 20;
    }
    if let Some(rows) = take_number(&mut args, "--sample") {
        options.lines.sample = rows;
    }
    options.record = args.iter().position(|a| a == "--record").map(|i| args.remove(i)).is_some();
    let [sql] = &args[..] else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let engine = Engine::new(options);
    let start = Instant::now();
    let result = match engine.query(sql) {
        Ok(result) => result,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let total = start.elapsed();
    // Whoever reads the output may stop early.
    let _ = print(&result);
    for note in &result.record {
        eprintln!("{:>8.2} ms  {}", note.at.as_secs_f64() * 1000.0, note.text);
    }
    if timing {
        let compiled = &result.compiled;
        eprintln!("{total:.1?} in total. Generated {} kernels in {:.1?}, added up over all threads.", compiled.kernels, compiled.time);
    }
    // Nobody has to wait for closing connections and files, or for freeing memory.
    std::process::exit(0)
}

/// Removes an option and the number after it.
fn take_number(args: &mut Vec<String>, name: &str) -> Option<usize> {
    let at = args.iter().position(|a| a == name)?;
    let number = args.get(at + 1)?.parse().ok()?;
    args.drain(at..at + 2);
    Some(number)
}

fn print(result: &QueryResult) -> io::Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    writeln!(out, "{}", result.names.join("\t"))?;
    for row in result.rows.iter() {
        for (i, value) in row.enumerate() {
            let tab = if i == 0 { "" } else { "\t" };
            match value {
                Some(value) => write!(out, "{tab}{value}")?,
                None => write!(out, "{tab}NULL")?,
            }
        }
        writeln!(out)?;
    }
    out.flush()
}
