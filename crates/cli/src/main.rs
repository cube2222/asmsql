//! Runs a query over Parquet files:
//!
//! ```sh
//! sqlasm "SELECT sum(v), count(*) FROM 'ints.parquet' WHERE a < 500000"
//! ```

use runtime::{Engine, Options};
use std::{process::ExitCode, time::Instant};

const USAGE: &str = "usage: sqlasm [--timing] <query>

Tables are paths of Parquet files, such as 'hits.parquet' or 'hits_*.parquet'.";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let timing = args.iter().position(|a| a == "--timing").map(|i| args.remove(i)).is_some();
    let [sql] = &args[..] else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let engine = Engine::new(Options::default());
    let start = Instant::now();
    let result = match engine.query(sql) {
        Ok(result) => result,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let total = start.elapsed();
    println!("{}", result.names.join("\t"));
    for row in &result.rows {
        let cells: Vec<String> = row.iter().map(|v| v.map_or("NULL".into(), |v| v.to_string())).collect();
        println!("{}", cells.join("\t"));
    }
    if timing {
        let compiled = &result.compiled;
        eprintln!("{total:.1?} in total. Generated {} kernels in {:.1?}, added up over all threads.", compiled.kernels, compiled.time);
    }
    ExitCode::SUCCESS
}
