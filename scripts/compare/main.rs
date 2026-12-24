//! Runs queries from standard input, one per line, again and again: repeat <seconds per query>. Prints the best time of
//! each in milliseconds.

use runtime::{Engine, Options, use_large_regions};
use std::time::Instant;

fn main() {
    use_large_regions();
    let seconds: f64 = std::env::args().nth(1).unwrap().parse().unwrap();
    let engine = Engine::new(Options::default());
    for sql in std::io::stdin().lines().map(Result::unwrap) {
        let (start, mut best) = (Instant::now(), f64::MAX);
        while start.elapsed().as_secs_f64() < seconds {
            let run = Instant::now();
            std::hint::black_box(engine.query(&sql).unwrap());
            best = best.min(run.elapsed().as_secs_f64() * 1000.0);
        }
        println!("{best:.3}");
    }
}
