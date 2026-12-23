//! Runs a query over Parquet files:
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

const USAGE: &str = "usage: sqlasm [--timing] [--query-memory <megabytes>] <query>

Tables are paths of Parquet files, such as 'hits.parquet', 'hits_*.parquet' or
's3://bucket/hits/*.parquet'. For S3, it uses the same settings as AWS's own tools.
Groups, sorting and the result may take half of the machine's memory, unless there's another limit.";

fn main() -> ExitCode {
    use_large_regions();
    allow_many_files();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let timing = args.iter().position(|a| a == "--timing").map(|i| args.remove(i)).is_some();
    let mut options = Options::default();
    if let Some(at) = args.iter().position(|a| a == "--query-memory")
        && let Some(Ok(megabytes)) = args.get(at + 1).map(|a| a.parse::<usize>())
    {
        options.query_memory = megabytes << 20;
        args.drain(at..at + 2);
    }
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
    if timing {
        let compiled = &result.compiled;
        eprintln!("{total:.1?} in total. Generated {} kernels in {:.1?}, added up over all threads.", compiled.kernels, compiled.time);
    }
    // Nobody has to wait for closing connections and files, or for freeing memory.
    std::process::exit(0)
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
