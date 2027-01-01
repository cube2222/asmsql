//! Compares the offsets of time zones with those of Python, which reads the same files with its own code.

use compiler::{Zone, days};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

const HOUR: i64 = 3_600_000_000;

/// Zones where something is unusual: parts of an hour, summer time that begins in autumn or makes it earlier, days that were skipped or came twice, and rules that have changed
/// many times.
const ZONES: [&str; 24] = [
    "Europe/Warsaw", "Europe/London", "Europe/Dublin", "Europe/Moscow", "Europe/Istanbul", "America/New_York", "America/Los_Angeles", "America/St_Johns", "America/Sao_Paulo", "America/Juneau", "America/Caracas", "Asia/Kathmandu",
    "Asia/Kolkata", "Asia/Tehran", "Asia/Gaza", "Asia/Manila", "Asia/Pyongyang", "Australia/Lord_Howe", "Australia/Adelaide", "Pacific/Apia", "Pacific/Chatham", "Pacific/Kiritimati", "Africa/Casablanca", "Antarctica/Troll",
];

/// All of them, by the names of their files.
fn all_zones(folder: &Path, prefix: &str, zones: &mut Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(folder).unwrap().map(|entry| entry.unwrap()).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = format!("{prefix}{}", entry.file_name().to_str().unwrap());
        // These have other names for all others, or count leap seconds.
        if ["posix", "right"].contains(&&name[..]) {
            continue;
        }
        match entry.path().is_dir() {
            true => all_zones(&entry.path(), &format!("{name}/"), zones),
            false if std::fs::read(entry.path()).unwrap().starts_with(b"TZif") && !["localtime", "posixrules", "Factory"].contains(&&name[..]) => zones.push(name),
            false => {}
        }
    }
}

#[test]
fn offsets() {
    let year = |year: i64| days(year, 1, 1) * 24;
    let mut asked: Vec<(String, i64, i64, i64)> = vec![];
    for zone in ZONES {
        // Every hour, in years with many changes, around the end of what most files have, and later, when only the rule says it.
        for (first, last) in [(1915, 1920), (1940, 1946), (1974, 1977), (1994, 1997), (2010, 2013), (2023, 2027), (2036, 2040), (2099, 2101), (2399, 2401), (2436, 2442)] {
            asked.push((zone.into(), year(first), year(last), 1));
        }
        asked.push((zone.into(), year(1800), year(9999), 24 * 37 + 5));
    }
    let mut zones = vec![];
    all_zones(Path::new("/usr/share/zoneinfo"), "", &mut zones);
    assert!(zones.len() > 400, "{}", zones.len());
    asked.extend(zones.into_iter().map(|zone| (zone, year(1850), year(2060), 24 * 9 + 1)));

    // Python takes nearly all of the time, so several of them do that at once.
    let threads = 8;
    let changes: usize = std::thread::scope(|scope| {
        let parts: Vec<_> = (0..threads).map(|thread| asked.iter().skip(thread).step_by(threads).collect::<Vec<_>>()).map(|part| scope.spawn(move || compare(&part))).collect();
        parts.into_iter().map(|part| part.join().unwrap()).sum()
    });
    println!("{} ranges with {changes} changes", asked.len());
}

/// Given zones, the first and last hour since 1970, and the hours between two times. Returns how many changes there were.
fn compare(asked: &[&(String, i64, i64, i64)]) -> usize {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/generated/zones.py");
    let mut python = Command::new("python3").arg("-I").arg(script).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let input: String = asked.iter().map(|(zone, first, last, step)| format!("{zone} {first} {last} {step}\n")).collect();
    let mut stdin = python.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let output = python.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    let output = String::from_utf8(output.stdout).unwrap();
    let mut lines = output.lines();
    let mut changes = 0;
    for (name, first, last, step) in asked {
        let zone = Zone::named(name).unwrap();
        for is_local in [false, true] {
            let mut before = None;
            let ours = (*first..*last).step_by(*step as usize).enumerate().filter_map(|(position, hour)| {
                let offset = zone.offset(hour * HOUR, is_local) / 1_000_000;
                (before.replace(offset) != Some(offset)).then(|| format!("{position}:{offset}"))
            });
            let ours: Vec<String> = ours.collect();
            changes += ours.len();
            assert_eq!(ours.join(" "), lines.next().unwrap(), "{name} from hour {first} on, in steps of {step}, {}", if is_local { "for local times" } else { "for times in UTC" });
        }
    }
    changes
}
