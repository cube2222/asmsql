//! Random numbers for tests, and other things that the tests of several crates need. All of them take theirs from here, so that `RANDOM_SEED` gives each of them other ones. That's how `scripts/random_tests.py` looks for
//! new cases. Without it, they're always the same.

pub mod guard;
pub mod samples;
pub mod snappy;
pub mod zstd;

use std::{fs, ops::Range, path::PathBuf, sync::LazyLock};

static SEED: LazyLock<u64> = LazyLock::new(|| {
    let seed = number("RANDOM_SEED", 0);
    // The script finds out from this which tests are random.
    eprintln!("Random numbers with RANDOM_SEED={seed}");
    seed
});

pub fn number(name: &str, usual: u64) -> u64 {
    std::env::var(name).map_or(usual, |value| value.parse().unwrap_or_else(|_| panic!("{name} is a number")))
}

/// The next number of SplitMix64. Any state is fine to start with.
pub fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e3779b97f4a7c15);
    mixed(state.wrapping_add(SEED.wrapping_mul(0xd1342543de82ef95)))
}

fn mixed(z: u64) -> u64 {
    let z = (z ^ z >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
    let z = (z ^ z >> 27).wrapping_mul(0x94d049bb133111eb);
    z ^ z >> 31
}

/// The seeds of a test that makes something larger from each of them, such as tables with queries. The variable `first` says where to start, and `count` how many
/// there are, so that a failure can be repeated without all the others.
pub fn seeds(first: &str, count: &str, usual: u64) -> Range<u64> {
    let start = number(first, 1 + *SEED * usual);
    start..start + number(count, usual)
}

/// What has to be set as well to repeat a failure.
pub fn repeat() -> String {
    if *SEED == 0 { String::new() } else { format!("RANDOM_SEED={} ", *SEED) }
}

/// Where a test tries everything in several ways: all of them, or with `RANDOM_SEED` only the first one, which is the usual one, and one or two others. That leaves time for
/// more seeds, and each of them has other ways. `seed` is for tests that ask several times, and `RANDOM_WAYS` says how many others there are.
pub fn some_of<T>(seed: u64, ways: Vec<T>) -> Vec<T> {
    // A test that only asks for this isn't a random one, so this doesn't print anything.
    let chosen = number("RANDOM_SEED", 0);
    if chosen == 0 || ways.len() < 3 {
        return ways;
    }
    let others = number("RANDOM_WAYS", 1 + ways.len() as u64 / 10) as usize;
    let mut state = (chosen ^ seed.rotate_left(32)).wrapping_mul(0x9e3779b97f4a7c15);
    let mut picked: Vec<usize> = (1..ways.len()).collect();
    while picked.len() > others {
        state = mixed(state.wrapping_add(1));
        picked.swap_remove((state % picked.len() as u64) as usize);
    }
    ways.into_iter().enumerate().filter(|(number, _)| *number == 0 || picked.contains(number)).map(|(_, way)| way).collect()
}

/// Numbers that only depend on where they start.
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        next(&mut self.0)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (next(&mut self.0) % n as u64) as usize
    }
}

/// A folder for temporary files, which disappears with it.
pub struct Folder(pub PathBuf);

impl Folder {
    pub fn new(name: &str) -> Folder {
        let folder = std::env::temp_dir().join(format!("asmsql-{name}-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        Folder(folder)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        _ = fs::remove_dir_all(&self.0);
    }
}
