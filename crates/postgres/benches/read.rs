//! How long it takes to read a result, and where the time goes:
//!
//! ```text
//! cargo bench -p postgres --bench read -- postgres://... "SELECT ..." int8,decimal(15,2),text?
//! ```
//!
//! The last argument says what the columns are, and a `?` that one can be null. Without it, rows are only received.

use postgres::{Environment, Event, Query, Server, Settings, kernels::{Field, Found, Kind, Reader, Shape}};
use std::time::Instant;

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
        _ => {
            let (digits, scale) = name.strip_prefix("decimal(").and_then(|rest| rest.strip_suffix(')')?.split_once('.')).unwrap_or_else(|| panic!("`{name}` isn't known. A decimal is `decimal(15.2)`"));
            Kind::Decimal { digits: digits.parse().unwrap(), scale: scale.parse().unwrap() }
        }
    };
    Field { kind, nullable }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Cargo adds one of its own.
    let arguments: Vec<String> = std::env::args().skip(1).filter(|argument| argument != "--bench").collect();
    let [url, sql, rest @ ..] = &arguments[..] else { panic!("it needs a URL and a query") };
    let server = Server::new(Settings::new(url, "read", &Environment::of_process())?)?;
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
