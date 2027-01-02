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
use print::{Printer, print_error};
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

const USAGE: &str = "usage: asmsql [<options>] [<statements>]";

const HELP: &str = "
Without statements, it starts a session, where everything lasts: views, tables, and what's known about files. Statements can
also come from a file or from another program, as in `asmsql -f report.sql` and `asmsql < report.sql`. There can be several with
semicolons in between: queries, COPY, CREATE VIEW, CREATE TEMP TABLE, DROP, ATTACH, DETACH, SHOW TABLES, DESCRIBE, SUMMARIZE,
EXPLAIN and EXPLAIN ANALYZE. If one of them fails, those after it don't run.

  -f <file>                runs the statements in a file
  --query-memory <MB>      how much memory groups, sorted rows, joins and the result can take. Half of the machine's by default
  --spill <folder>         where groups, sorted rows, joined tables, results and temporary tables go that don't fit. These files
                           have no names, and are gone once nobody needs them
  --spill-limit <MB>       how much of the disk a query can take for that. Without it, as much as there is
  --time-zone <name>       where timestamps with a time zone are shown, such as Europe/Warsaw. Otherwise, as on the machine
  --sample <rows>          how many rows of a CSV or JSON file say which columns it has, and of what types. 1000 by default
  --union-by-name          all files of a table say what its columns are, and not only the first one: they're matched by their
                           names, missing ones are null, and types get larger where they differ
  --no-folders             folders such as 'events/year=2024/*.parquet' aren't columns
  --no-init                doesn't run ~/.config/asmsql/init.sql first
  --timing                 says how much code was generated, and how long that took
  --record                 says what was decided while a query ran
  --without <optimization> leaves out an optimization as --record calls it, which shows what it's worth
  --groups-first <when>    whether rows are grouped before a join: always or never
  --help, --version

Tables are paths of files, such as 'hits.parquet', 'hits_*.parquet', 's3://bucket/hits/*.parquet' or
'https://example.com/hits.parquet'. For S3, it uses the same settings as AWS's own tools. Besides Parquet, it reads JSON with an
array or many objects ('.json', '.jsonl', '.ndjson'), and values with commas, semicolons, bars or tabs in between ('.csv',
'.tsv'). Both can be compressed ('.csv.gz', '.json.zst'). Files with other options can be read with read_csv, read_json and
read_parquet, such as read_csv('x.txt', delim = ';', nullstr = 'NA', union_by_name = true).

ATTACH 'postgres://anna@db.example.com/shop' AS shop makes the tables of a PostgreSQL database available, such as
shop.public.orders. It uses the same settings as psql, so the password can be in ~/.pgpass, where nobody else sees it.
How a server lets us in is remembered in ~/.local/state/asmsql/postgres_servers, which makes the next call faster. There are no
passwords and no names of users in there, and ATTACH '...' AS shop (REMEMBER false) turns it off.

COPY (SELECT ...) TO 'result.parquet' writes a file. It can also be CSV or JSON, and have options, such as (HEADER false,
DELIMITER ';', QUOTE '\"', NULL 'NA') for CSV, or (COMPRESSION zstd, ROW_GROUP_SIZE 100000) for Parquet. With
(PARQUET_VERSION v2), Parquet files are smaller, but not every other program can read them. A file appears once it's
complete, and replaces another one with that name. 'result.csv.gz' and 'result.csv.zst' are compressed. With (FORMAT parquet,
PARTITION_BY (a, b)), it's a folder with files such as 'a=1/b=2/data_0.parquet'. Both can also be on S3, such as
's3://bucket/result.parquet'.

What should always be there can be in ~/.config/asmsql/init.sql, which runs first. It can have ATTACH and CREATE VIEW.";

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
            eprintln!("there's no optimization called \"{name}\", only {}", names.map(|name| format!("\"{name}\"")).collect::<Vec<_>>().join(", "));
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
            eprintln!("{USAGE}\n`asmsql --help` says more.");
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
    if let Err(error) = session.run(sql, &Cancel::new(), |result| printer.print(&result)) {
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
        eprintln!("warning: others can read {name}, which has a password. `chmod 600 {name}` changes that.");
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
