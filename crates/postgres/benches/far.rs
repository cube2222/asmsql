//! How long whole calls take if the server is far away, by the time that a round trip takes, and with or without what an earlier call has written down about the server. It starts a server of its own.
//!
//! ```text
//! cargo bench -p postgres --bench far
//! ```

#[path = "../tests/common/mod.rs"]
mod common;

use common::{ENCODED, Postgres, ask, far_away, open};
use postgres::{Memory, Postgres as Source};
use runtime::{Cancel, Engine, Options};
use std::{fs::Permissions, os::unix::fs::PermissionsExt, process::Command, time::{Duration, Instant}};
use tokio::runtime::Runtime;

const RUNS: usize = 5;

const QUERIES: [(&str, &str); 7] = [
    ("one row, by its key", "SELECT note FROM pg.orders WHERE id = 77777"),
    ("some rows, with another index", "SELECT count(*) FROM pg.orders WHERE customer = 77"),
    ("a small table", "SELECT count(*) FROM pg.names"),
    ("a join of both", "SELECT count(*) FROM pg.orders AS o JOIN pg.names AS n ON o.customer = n.id WHERE n.name = 'name 5'"),
    ("the first 10 with a condition", "SELECT id FROM pg.orders WHERE note LIKE '%7%' LIMIT 10"),
    ("one row, five times", "SELECT note FROM pg.orders WHERE id = 1; SELECT note FROM pg.orders WHERE id = 2; SELECT note FROM pg.orders WHERE id = 3; SELECT note FROM pg.orders WHERE id = 4; SELECT note FROM pg.orders WHERE id = 5"),
    ("a million rows", "SELECT sum(id), sum(customer) FROM pg.orders"),
];

fn main() {
    let certificate = |folder: &std::path::Path| {
        let arguments = "req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -noenc -keyout server.key -subj /CN=server -out server.crt";
        assert!(Command::new("openssl").args(arguments.split_whitespace()).current_dir(folder).output().unwrap().status.success());
        std::fs::set_permissions(folder.join("server.key"), Permissions::from_mode(0o600)).unwrap();
    };
    let Some(server) = Postgres::start("ssl = on\nssl_cert_file = 'server.crt'\nssl_key_file = 'server.key'\nshared_buffers = 256MB", certificate) else { return };
    let runtime = Runtime::new().unwrap();
    runtime.block_on(async {
        let mut connection = open(&server.url("trusted")).await;
        for sql in [
            "CREATE TABLE orders AS SELECT n AS id, n % 10007 AS customer, 'note ' || n AS note, repeat('x', 60) AS filler FROM generate_series(1, 1000000) AS s(n)",
            "ALTER TABLE orders ADD PRIMARY KEY (id)",
            "CREATE INDEX ON orders (customer)",
            "CREATE TABLE names AS SELECT n AS id, 'name ' || n AS name FROM generate_series(1, 1000) AS s(n)",
            "GRANT SELECT ON orders, names TO scram",
            "VACUUM ANALYZE",
        ] {
            ask(&mut connection, sql).await.unwrap();
        }
    });
    let root = format!("sslmode=verify-ca&sslrootcert={}/server.crt", server.folder.display());
    let scram = format!("scram:{ENCODED}");
    let memory = Memory::new(server.folder.join("memory/servers"), |warning| panic!("{warning}"));
    for (how, user, settings, memory) in [
        ("without a password or TLS", "trusted", "sslmode=disable", None),
        ("without a password or TLS, and known from before", "trusted", "sslmode=disable", Some(&memory)),
        ("with SCRAM and TLS", &scram, "sslmode=require", None),
        ("with SCRAM and TLS, and known from before", &scram, "sslmode=require", Some(&memory)),
        ("with SCRAM and a certificate that's checked", &scram, &root, None),
        ("with SCRAM and a certificate that's checked, and known from before", &scram, &root, Some(&memory)),
    ] {
        let engine = Engine::new(Options::default()).with_source(Source { memory: memory.cloned() });
        println!("{how}, until the last result is there, and until the call is over, in ms:");
        let far = [10, 50].map(|trip| (format!("{trip} ms away"), runtime.block_on(far_away(server.port, Duration::from_millis(trip)))));
        let places = [&[("here".to_string(), server.port)][..], &far].concat();
        for (name, sql) in QUERIES {
            let times = places.iter().map(|(place, port)| {
                let sql = format!("ATTACH 'postgres://{user}@127.0.0.1:{port}/postgres?{settings}' AS pg; {sql}");
                let mut runs: Vec<[Duration; 2]> = (0..RUNS).map(|_| {
                    let (start, mut last) = (Instant::now(), Duration::ZERO);
                    engine.run_all(&sql, &Cancel::new(), |_| last = start.elapsed()).unwrap();
                    [last, start.elapsed()]
                }).collect();
                runs.sort();
                let [last, all] = runs[RUNS / 2].map(|time| time.as_secs_f64() * 1e3);
                format!("{place}: {last:6.1} {all:6.1}")
            });
            println!("   {name:32} {}", times.collect::<Vec<_>>().join("   "));
        }
    }
}
