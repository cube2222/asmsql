//! Runs queries over files:
//!
//! ```sh
//! asmsql "SELECT sum(v), count(*) FROM 'ints.parquet' WHERE a < 500000"
//! asmsql "COPY (SELECT a, sum(v) AS total FROM 'ints.parquet' GROUP BY a) TO 'totals.csv'"
//! asmsql "CREATE VIEW few AS SELECT * FROM 'ints.parquet' WHERE a < 500000; SELECT sum(v) FROM few; SELECT max(v) FROM few"
//! ```

mod table;

use lines::{CsvFormat, JsonFormat, LineOptions};
use parquet::{ParquetFormat, ParquetOptions, SkipOptions};
use runtime::{Cancel, Engine, Folder, GroupsFirst, Init, Optimization, Options, QueryResult, Zone, allow_many_files, clean_up_at_signals, use_large_regions};
use std::{
    env,
    fs::File,
    io::{self, BufWriter, ErrorKind, Read, Write},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    time::Instant,
};
use table::{Look, printable_lines};

const USAGE: &str = "usage: asmsql [--help] [--version] [--timing] [--record] [--without <optimization>] [--groups-first <always or never>] [--query-memory <megabytes>] [--spill <folder>] [--spill-limit <megabytes>] [--sample <rows>] [--no-folders] [--no-init] [--union-by-name] [--time-zone <name>] <statements>

There can be several statements with semicolons in between: queries, COPY, CREATE VIEW, DROP VIEW, ATTACH, DESCRIBE,
EXPLAIN and EXPLAIN ANALYZE. If one of them fails, those after it don't run. Views are gone at the end.
What should always be there can be in ~/.config/asmsql/init.sql, which runs first, unless there's --no-init. It can have ATTACH
and CREATE VIEW.

Tables are paths of files, such as 'hits.parquet', 'hits_*.parquet', 's3://bucket/hits/*.parquet' or
'https://example.com/hits.parquet'. For S3, it uses the same settings as AWS's own tools. Besides Parquet, it reads JSON with an array or many objects
('.json', '.jsonl', '.ndjson'), and values with commas, semicolons, bars or tabs in between ('.csv', '.tsv'). Both can be
compressed ('.csv.gz', '.json.zst').
The first 1000 rows of these say which columns there are, and what their types are, unless there's another number.
Folders such as 'events/year=2024/*.parquet' are columns as well, unless there's --no-folders.
The first of several files says what the columns are. With --union-by-name, all of them do: columns are matched by their names,
missing ones are null, and types get larger where they differ.
Files with other options can be read with read_csv, read_json and read_parquet, such as read_csv('x.txt', delim = ';', nullstr =
'NA', union_by_name = true).
ATTACH 'postgres://anna@db.example.com/shop' AS shop makes the tables of a PostgreSQL database available, such as
shop.public.orders. It uses the same settings as psql, so the password can be in ~/.pgpass, where nobody else sees it.
COPY (SELECT ...) TO 'result.parquet' writes a file. It can also be CSV or JSON, and have options, such as (HEADER false,
DELIMITER ';', QUOTE '\"', NULL 'NA') for CSV, or (COMPRESSION zstd, ROW_GROUP_SIZE 100000) for Parquet. With
(PARQUET_VERSION v2), Parquet files are smaller, but not every other program can read them. A file appears once it's
complete, and replaces another one with that name. 'result.csv.gz' and 'result.csv.zst' are compressed. With (FORMAT parquet,
PARTITION_BY (a, b)), it's a folder with files such as 'a=1/b=2/data_0.parquet'. Both can also be on S3, such as
's3://bucket/result.parquet'.
Groups, sorting, joins and the result may take half of the machine's memory, unless there's another limit. With --spill,
groups, sorted rows and joined tables that don't fit go to a folder while the query runs. Its files have no names, and are
gone after that. They can take as much of the disk as there is, unless there's a limit as well with --spill-limit. The result
still has to fit, unless COPY writes it to a file.
Timestamps with a time zone are shown in the one of the machine, or in another one such as Europe/Warsaw.
With --record, it says what it decided while the query ran. To see what a decision is worth, --without leaves out an
optimization as it's called there, and --groups-first says whether rows are grouped before a join.";

fn main() -> ExitCode {
    use_large_regions();
    allow_many_files();
    clean_up_at_signals();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| ["--help", "-h"].contains(&&arg[..])) {
        println!("{USAGE}");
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
    let [sql] = &args[..] else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let can_spill = options.spill.to.is_some();
    // The engine works without any of these.
    let engine = Engine::new(options)
        .with_format(CsvFormat { options: of_lines.clone() })
        .with_format(JsonFormat { options: of_lines })
        .with_format(ParquetFormat { options: of_parquet })
        .with_format(vortex::VortexFormat::default())
        .with_source(postgres::Postgres);
    let mut session = engine.single_call();
    if !leaves_out_init && let Err(error) = init().and_then(|init| init.map_or(Ok(()), |init| session.start(&init).map_err(|error| error.to_string()))) {
        eprintln!("error: {error}");
        return ExitCode::FAILURE;
    }
    let look = Look::of_output();
    let (mut start, mut is_first, mut is_broken) = (Instant::now(), true, false);
    let done = session.run(sql, &Cancel::new(), |result| {
        let total = start.elapsed();
        let mut out = BufWriter::new(io::stdout().lock());
        // There's an empty line between two results.
        let between = if is_first { Ok(()) } else { writeln!(out).map_err(Unprinted::from) };
        let printed = between.and_then(|()| match &look {
            Some(look) => look.print(&mut out, &result, total),
            None => print_values(&mut out, &result),
        });
        if let Err(Unprinted::Broken(error)) = printed.and_then(|()| Ok(out.flush()?)) {
            print_error(&error);
            is_broken = true;
        }
        for note in &result.record {
            eprintln!("{:>8.2} ms  {}", note.at.as_secs_f64() * 1000.0, printable_lines(&note.text));
        }
        if timing {
            let compiled = &result.compiled;
            eprintln!("{total:.1?} in total. Generated {} kernels in {:.1?}, added up over all threads.", compiled.kernels, compiled.time);
        }
        (start, is_first) = (Instant::now(), false);
    });
    if let Err(error) = done {
        print_error(&error);
        match error {
            runtime::Error::QueryMemory(_) if !can_spill => eprintln!("With `--spill <folder>`, groups, sorted rows and joined tables that don't fit go to files there while the query runs. `--query-memory <MB>` changes the limit."),
            runtime::Error::QueryMemory(_) | runtime::Error::MustFit { .. } => eprintln!("`--query-memory <MB>` changes the limit."),
            runtime::Error::DiskLimit(_) => eprintln!("`--spill-limit <MB>` changes the limit."),
            _ => {}
        }
        return ExitCode::FAILURE;
    }
    // Something that was attached may still have to stop a query on its server.
    drop(session);
    // Nobody has to wait for closing files, or for freeing memory.
    std::process::exit(is_broken as i32)
}

/// It can have names and values from a file.
fn print_error(error: &runtime::Error) {
    eprintln!("error: {}", printable_lines(&error.to_string()));
}

/// What runs before each call, if there's a file for that.
fn init() -> Result<Option<Init>, String> {
    let folder = env::var_os("XDG_CONFIG_HOME").filter(|folder| !folder.is_empty()).map_or_else(|| env::home_dir().unwrap_or_default().join(".config"), PathBuf::from);
    let path = folder.join("asmsql/init.sql");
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

/// Why not all of a result is in the output.
enum Unprinted {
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
