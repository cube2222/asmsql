//! Runs queries over files:
//!
//! ```sh
//! asmsql "SELECT sum(v), count(*) FROM 'ints.parquet' WHERE a < 500000"
//! asmsql "COPY (SELECT a, sum(v) AS total FROM 'ints.parquet' GROUP BY a) TO 'totals.csv'"
//! asmsql "CREATE VIEW few AS SELECT * FROM 'ints.parquet' WHERE a < 500000; SELECT sum(v) FROM few; SELECT max(v) FROM few"
//! asmsql -f report.sql
//! asmsql
//! ```
//!
//! The last one starts a [session].

mod history;
mod print;
mod session;
mod table;
mod typing;
mod words;

use lines::{CsvFormat, JsonFormat, LineOptions};
use parquet::{ParquetFormat, ParquetOptions, SkipOptions};
use postgres::Memory;
use print::{Printer, WIDEST, print_error, print_record};
use table::Look;
use runtime::{Cancel, Engine, Folder, GroupsFirst, Init, Optimization, Options, Zone, allow_many_files, clean_up_at_signals, use_large_regions};
use std::{
    env,
    fs::{self, File},
    io::{self, ErrorKind, IsTerminal, Read},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
};

const USAGE: &str = "usage: asmsql [OPTIONS] [SQL]";

const HELP: &str = "
Runs SQL on files and PostgreSQL databases. Without SQL, starts an interactive session.
SQL can also come from stdin: asmsql < report.sql

Options:
  -f FILE              Run SQL from a file
  --query-memory MB    Memory limit for a query (default: half of RAM)
  --spill DIR          Spill to temporary files in DIR at the memory limit
  --spill-limit MB     Disk limit for a query (default: none)
  --time-zone NAME     Time zone for timestamps, e.g. Europe/Warsaw (default: system)
  --sample ROWS        Rows to read for CSV and JSON column types (default: 1000)
  --union-by-name      Match columns of multiple files by name, not by the first file
  --no-folders         Don't read columns from folders like year=2024
  --no-init            Don't run ~/.config/asmsql/init.sql
  --timing             Show compile time
  --record             Show how each query ran
  --without NAME       Disable an optimization, by its name in --record
  --groups-first WHEN  Group before joins: always, never (default: adaptive)
  -h, --help           Show this help
  -V, --version        Show the version

Statements:
  SELECT, COPY, CREATE VIEW, CREATE TEMP TABLE, DROP, ATTACH, DETACH, SHOW TABLES,
  DESCRIBE, SUMMARIZE, EXPLAIN, EXPLAIN ANALYZE

Files:
  SELECT * FROM 'hits.parquet'
  SELECT * FROM 'logs/*.csv.gz'
  SELECT * FROM 's3://bucket/hits/*.parquet'
  SELECT * FROM 'https://example.com/hits.json'
  SELECT * FROM read_csv('x.txt', delim = ';', nullstr = 'NA')

  Formats: .parquet, .vortex, .csv, .tsv, .json, .jsonl, .ndjson. Text files can be .gz or .zst.
  S3 uses the settings of the AWS CLI.

PostgreSQL:
  ATTACH 'postgres://anna@db.example.com/shop' AS shop
  SELECT * FROM shop.public.orders

  Uses the settings of psql, including ~/.pgpass. Connection settings that worked are cached in
  ~/.local/state/asmsql/postgres_servers, without users and passwords. ATTACH '...' AS shop
  (REMEMBER false) turns that off.

Writing files:
  COPY (SELECT ...) TO 'result.parquet' (COMPRESSION zstd, ROW_GROUP_SIZE 100000)
  COPY (SELECT ...) TO 'result.csv.gz' (HEADER false, DELIMITER ';', QUOTE '\"', NULL 'NA')
  COPY (SELECT ...) TO 's3://bucket/result' (FORMAT parquet, PARTITION_BY (a, b))

  Existing files are replaced once the new one is complete. (PARQUET_VERSION v2) makes smaller
  Parquet files that some programs can't read.

~/.config/asmsql/init.sql runs before each call. It can contain ATTACH and CREATE VIEW.";

fn main() -> ExitCode {
    use_large_regions();
    allow_many_files();
    clean_up_at_signals(session::goes_on_after);
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| ["--help", "-h"].contains(&&arg[..])) {
        println!("{USAGE}\n{HELP}");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| ["--version", "-V"].contains(&&arg[..])) {
        println!("asmsql {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let timing = args.iter().position(|a| a == "--timing").map(|i| args.remove(i)).is_some();
    let (mut options, mut of_parquet, mut of_lines) = (Options::default(), ParquetOptions::default(), LineOptions::default());
    if let Some(megabytes) = take_number(&mut args, "--query-memory") {
        options.query_memory = megabytes << 20;
    }
    if let Some(folder) = take_value(&mut args, "--spill") {
        options.spill.to = Some(Arc::new(Folder(folder.into())));
    }
    options.spill.limit = take_number(&mut args, "--spill-limit").map(|megabytes| (megabytes as u64) << 20);
    if let Some(rows) = take_number(&mut args, "--sample") {
        of_lines.sample = rows;
    }
    options.folders = args.iter().position(|a| a == "--no-folders").map(|i| args.remove(i)).is_none();
    options.by_name = args.iter().position(|a| a == "--union-by-name").map(|i| args.remove(i)).is_some();
    options.time_zone = match take_value(&mut args, "--time-zone").map_or_else(Zone::local, |name| Zone::named(&name)) {
        Ok(zone) => zone,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    let leaves_out_init = args.iter().position(|a| a == "--no-init").map(|i| args.remove(i)).is_some();
    options.record = args.iter().position(|a| a == "--record").map(|i| args.remove(i)).is_some();
    while let Some(name) = take_value(&mut args, "--without") {
        if of_parquet.skip.without(&name) {
            continue;
        }
        let Some(optimization) = Optimization::ALL.into_iter().find(|optimization| optimization.to_string() == name) else {
            let names = Optimization::ALL.iter().map(|optimization| optimization.to_string()).chain(SkipOptions::NAMES.map(String::from));
            eprintln!("error: unknown optimization \"{name}\". Available: {}", names.map(|name| format!("\"{name}\"")).collect::<Vec<_>>().join(", "));
            return ExitCode::from(2);
        };
        options.optimizer.without.insert(optimization);
    }
    if let Some(way) = take_value(&mut args, "--groups-first") {
        options.joins.groups_first = match &way[..] {
            "always" => GroupsFirst::Always,
            "never" => GroupsFirst::Never,
            _ => GroupsFirst::Adaptive,
        };
    }
    let file = take_value(&mut args, "-f");
    // `None` if somebody is going to type.
    let sql = match (&args[..], file) {
        // `--timin` would be a comment.
        ([sql], None) if !sql.starts_with('-') || sql.contains(['\n', ' ']) => Ok(Some(sql.clone())),
        ([], Some(file)) => fs::read_to_string(&file).map(Some).map_err(|error| format!("{file}: {error}")),
        ([], None) if io::stdin().is_terminal() => Ok(None),
        ([], None) => io::read_to_string(io::stdin()).map(Some).map_err(|error| error.to_string()),
        _ => {
            eprintln!("{USAGE}\nTry `asmsql --help` for more information.");
            return ExitCode::from(2);
        }
    };
    let (sql, init) = match sql.and_then(|sql| Ok((sql, if leaves_out_init { None } else { init()? }))) {
        Ok(read) => read,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };
    let servers = Memory::new(folder_of("XDG_STATE_HOME", ".local/state").join("postgres_servers"), |warning| eprintln!("warning: {warning}"));
    // The engine works without any of these.
    let engine = Engine::new(options)
        .with_format(CsvFormat { options: of_lines.clone() })
        .with_format(JsonFormat { options: of_lines })
        .with_format(ParquetFormat { options: of_parquet })
        .with_format(vortex::VortexFormat::default())
        .with_source(postgres::Postgres { memory: Some(servers) });
    // Nobody has to wait for closing files, or for freeing memory, so the process just ends.
    let Some(sql) = sql else {
        let ended = session::converse(Box::leak(Box::new(engine)), init, timing);
        if let Err(error) = &ended {
            eprintln!("error: {error}");
        }
        std::process::exit(ended.is_err() as i32)
    };
    std::process::exit(!run(&engine, init, &sql, timing) as i32)
}

/// Runs a single script. Returns whether everything has worked.
fn run(engine: &Engine, init: Option<Init>, sql: &str, timing: bool) -> bool {
    let mut session = engine.single_call();
    if let Some(Err(error)) = init.map(|init| session.start(&init)) {
        print_error(&error, session.can_spill());
        return false;
    }
    let mut printer = Printer::new(timing);
    session.width = Look::of_output().map_or(WIDEST, |look| look.width.min(WIDEST));
    if let Err(error) = session.run(sql, &Cancel::new(), |result| printer.print(&result)) {
        print_record(&session.take_record());
        print_error(&error, session.can_spill());
        return false;
    }
    !printer.is_broken
}

/// What runs before each call, if there's a file for that.
fn init() -> Result<Option<Init>, String> {
    let path = folder_of("XDG_CONFIG_HOME", ".config").join("init.sql");
    let name = path.display().to_string();
    let read = || {
        let (mut file, mut sql) = (File::open(&path)?, String::new());
        file.read_to_string(&mut sql)?;
        Ok((file.metadata()?.permissions().mode(), sql))
    };
    let (mode, sql) = match read() {
        Ok(read) => read,
        Err(error) if ErrorKind::NotFound == io::Error::kind(&error) => return Ok(None),
        Err(error) => return Err(format!("{name}: {error}")),
    };
    if mode & 0o044 != 0 && has_password(&sql) {
        eprintln!("warning: {name} has a password and is readable by other users. Run `chmod 600 {name}`.");
    }
    Ok(Some(Init { name, sql }))
}

/// Our own folder in the one that a variable names, or otherwise at this place in the one of the user.
fn folder_of(variable: &str, usual: &str) -> PathBuf {
    env::var_os(variable).filter(|folder| !folder.is_empty()).map_or_else(|| env::home_dir().unwrap_or_default().join(usual), PathBuf::from).join("asmsql")
}

/// Such as `postgres://me:secret@localhost/shop`, or an option for it.
fn has_password(sql: &str) -> bool {
    let of_url = |rest: &str| rest.split(['/', '?', '\'', '"']).next().and_then(|host| host.rsplit_once('@')).is_some_and(|(user, _)| user.contains(':'));
    sql.split("://").skip(1).any(of_url) || sql.to_lowercase().contains("password")
}

/// Removes an option and the number after it.
fn take_number(args: &mut Vec<String>, name: &str) -> Option<usize> {
    take_value(args, name)?.parse().ok()
}

/// Removes an option and what's after it.
fn take_value(args: &mut Vec<String>, name: &str) -> Option<String> {
    let at = args.iter().position(|a| a == name).filter(|at| at + 1 < args.len())?;
    args.drain(at..at + 2).nth(1)
}
