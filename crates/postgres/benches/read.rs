//! How long it takes to read a table or a result, and where the time goes:
//!
//! ```text
//! cargo bench -p postgres --bench read -- postgres://... orders id,amount 4
//! cargo bench -p postgres --bench read -- postgres://... orders id,amount 4 totals
//! cargo bench -p postgres --bench read -- postgres://... orders id,amount 4 groups:kind
//! cargo bench -p postgres --bench read -- postgres://... "SELECT ..." int8,decimal(15.2),text?
//! ```
//!
//! For a table, there are its columns and how many connections there may be. With `totals`, the server calculates the sum or the largest value of each, and with `groups`, that's for each value of
//! another column. For a query, the last argument says what the columns are, and a `?` that one can be null. Without it, rows are only
//! received.

use extension::{Key, Partial, Zone};
use postgres::{
    Environment, Event, Query, Server, Settings,
    catalog::Name,
    conditions::Filter,
    groups::Grouped,
    kernels::{Field, Found, Kind, Reader, Shape},
    read::PartReader,
    scan::{Plan, Scan, Snapshot},
    types::{Reading, Sent},
};
use std::{sync::Arc, time::Instant};

/// In user mode and in the kernel, in seconds.
fn cpu() -> [f64; 2] {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    let usage = unsafe { usage.assume_init() };
    [usage.ru_utime, usage.ru_stime].map(|time| time.tv_sec as f64 + time.tv_usec as f64 / 1e6)
}

fn field(name: &str) -> Field {
    let (name, nullable) = name.strip_suffix('?').map_or((name, false), |name| (name, true));
    let kind = match name {
        "int2" => Kind::Number { bytes: 2 },
        "int4" | "float4" => Kind::Number { bytes: 4 },
        "int8" | "float8" => Kind::Number { bytes: 8 },
        "bool" => Kind::Boolean,
        "date" => Kind::Date,
        "timestamp" => Kind::Timestamp,
        "text" => Kind::Bytes,
        "uuid" => Kind::Uuid,
        _ => {
            let (digits, scale) = name.strip_prefix("decimal(").and_then(|rest| rest.strip_suffix(')')?.split_once('.')).unwrap_or_else(|| panic!("`{name}` isn't known. A decimal is `decimal(15.2)`"));
            Kind::Decimal { digits: digits.parse().unwrap(), scale: scale.parse().unwrap(), is_large: false }
        }
    };
    Field { kind, nullable }
}

/// Everything with a single thread, apart from the server.
async fn table(server: Arc<Server>, table: &str, columns: &str, connections: usize, totals: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    for _ in 0..3 {
        let (start, before) = (Instant::now(), cpu());
        let (snapshot, relations) = Snapshot::open(server.clone(), &[Name { schema: None, table: table.into() }], connections).await?;
        let known = start.elapsed();
        let column = |name: &str| {
            let number = relations[0].columns.iter().position(|column| column.name == name).unwrap_or_else(|| panic!("there's no column `{name}`"));
            (number, Reading::new(&relations[0].columns[number], Zone::utc()).unwrap())
        };
        let mut wanted: Vec<_> = columns.split(',').map(column).collect();
        let plan = Arc::new(match totals {
            None => Plan::new(&relations[0], &wanted, Filter::default(), None),
            Some(totals) => {
                let partial: Vec<Partial> = wanted.iter().enumerate().map(|(number, (_, reading))| {
                    let is_number = matches!(reading.sent, Sent::Value(Kind::Number { .. } | Kind::Decimal { .. }));
                    if is_number { Partial::Sum(number) } else { Partial::Max(number) }
                }).collect();
                let keys: Vec<usize> = totals.strip_prefix("groups:").map(|key| { wanted.push(column(key)); wanted.len() - 1 }).into_iter().collect();
                let groups = Grouped::new(&relations[0], &wanted, &keys.iter().copied().map(Key::from).collect::<Vec<_>>(), &partial).expect("the server can do that");
                groups.plan(&relations[0], &(0..keys.len() + partial.len()).collect::<Vec<_>>(), Filter::default())
            }
        });
        let (mut scan, mut reader) = (Scan::new(snapshot, plan.clone()), PartReader::new(plan));
        let (mut rows, mut first, mut parsing) = (0, None, 0.0);
        while let Some(part) = scan.next().await? {
            first.get_or_insert_with(|| start.elapsed());
            let start = Instant::now();
            reader.start(part);
            loop {
                match reader.next()? {
                    0 => break,
                    count => rows += count,
                }
            }
            parsing += start.elapsed().as_secs_f64();
        }
        let ([user, system], [user_before, system_before]) = (cpu(), before);
        println!(
            "{rows} rows: {:.3} s, of which reading them took {parsing:.3}. The table was known after {:.1} ms, and the first rows came after {:.1}. CPU: {:.3} + {:.3} s",
            start.elapsed().as_secs_f64(), known.as_secs_f64() * 1e3, first.unwrap_or_default().as_secs_f64() * 1e3, user - user_before, system - system_before,
        );
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Cargo adds one of its own.
    let arguments: Vec<String> = std::env::args().skip(1).filter(|argument| argument != "--bench").collect();
    let [url, sql, rest @ ..] = &arguments[..] else { panic!("it needs a URL and a query") };
    let server = Server::new(Settings::new(url, "read", &Environment::of_process())?)?;
    if let ([columns, connections, totals @ ..], false) = (rest, sql.contains(' ')) {
        return table(Arc::new(server), sql, columns, connections.parse()?, totals.first().map(|totals| &totals[..])).await;
    }
    let shape = rest.first().map(|fields| Shape { fields: fields.split(',').map(field).collect() });
    for _ in 0..3 {
        let mut reader = shape.clone().map(Reader::new);
        let (start, before) = (Instant::now(), cpu());
        let mut connection = server.connect(&[Query::new(sql)]).await?;
        let (mut rows, mut bytes, mut parsing, mut unusual) = (0, 0, 0.0, 0);
        while !connection.is_idle() {
            let Event::Rows(more) = connection.next().await? else { continue };
            (rows, bytes) = (rows + more.len(), bytes + more.bytes().len());
            let Some(reader) = &mut reader else { continue };
            let start = Instant::now();
            reader.start(more);
            loop {
                match reader.next() {
                    Found::Batch => unusual += reader.unusual().len(),
                    Found::End => break,
                    Found::Broken(at) => panic!("a row is broken: {:?}", &reader.rest(at)[..100]),
                }
            }
            parsing += start.elapsed().as_secs_f64();
        }
        let ([user, system], [user_before, system_before]) = (cpu(), before);
        println!(
            "{rows} rows, {:.0} MB: {:.3} s, of which the kernel for rows took {parsing:.3}. CPU: {:.3} + {:.3} s. {unusual} unusual values",
            bytes as f64 / 1e6, start.elapsed().as_secs_f64(), user - user_before, system - system_before,
        );
    }
    Ok(())
}
