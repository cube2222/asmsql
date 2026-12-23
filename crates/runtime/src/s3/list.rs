//! Lists the objects in a bucket.
//!
//! S3 returns at most 1000 keys at once, in order, and a page can only be requested by the key before it.
//! To avoid doing that one page after the other, the first page is small, and the keys after it are split
//! into sets, which are listed at the same time, and split again if they turn out to be large. The sets
//! are based on a guess of what the keys look like. If it's wrong, that only costs a few requests, because
//! every key belongs to exactly one set.

use super::bucket::Bucket;
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    io,
    ops::{ControlFlow, RangeInclusive},
    sync::Arc,
};
use tokio::task::JoinSet;

/// How many keys to ask for at first. A page with 100 keys takes about 25 ms, and one with 1000 keys 80.
const FIRST_PAGE: &str = "100";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Object {
    pub key: String,
    pub size: u64,
    #[serde(rename = "ETag")]
    pub etag: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Page {
    is_truncated: bool,
    #[serde(default)]
    contents: Vec<Object>,
}

/// All keys that start with `prefix` and are larger than `after`.
#[derive(Clone, Debug, PartialEq)]
struct Keys {
    prefix: String,
    after: Option<String>,
}

/// Calls the function with all objects whose keys start with the prefix, in any order.
pub async fn list(bucket: &Arc<Bucket>, prefix: &str, mut found: impl FnMut(Object) -> ControlFlow<()>) -> io::Result<()> {
    let mut listing = JoinSet::new();
    listing.spawn(list_page(bucket.clone(), Keys { prefix: prefix.into(), after: None }, Some(FIRST_PAGE)));
    while let Some(page) = listing.join_next().await {
        let (keys, page) = page.expect("listing doesn't panic")?;
        if page.is_truncated {
            let listed: Vec<&str> = page.contents.iter().map(|object| &object.key[..]).collect();
            for keys in rest(&listed, &keys.prefix) {
                listing.spawn(list_page(bucket.clone(), keys, None));
            }
        }
        if page.contents.into_iter().try_for_each(&mut found).is_break() {
            break;
        }
    }
    Ok(())
}

async fn list_page(bucket: Arc<Bucket>, keys: Keys, most: Option<&str>) -> io::Result<(Keys, Page)> {
    // Signatures need the names in order.
    let mut query = vec![("list-type", "2")];
    query.extend(most.map(|most| ("max-keys", most)));
    query.push(("prefix", &keys.prefix));
    query.extend(keys.after.as_ref().map(|after| ("start-after", &after[..])));
    let xml = bucket.list(&query).await?;
    let page = quick_xml::de::from_reader(&xml[..]).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok((keys, page))
}

/// Splits the keys that start with `prefix` and come after a page, given the page.
///
/// If a page has the keys from `part-0100` to `part-0199`, others probably start with `part-02` to
/// `part-09`, and `part-1` to `part-9`. The same can be true for digits further to the front, such as
/// those of a date.
fn rest(page: &[&str], prefix: &str) -> Vec<Keys> {
    let (first, last) = (page[0], page[page.len() - 1]);
    let varies = first.char_indices().zip(last.chars()).find(|((_, a), b)| a != b).map_or(first.len(), |((at, _), _)| at);
    // Names often have hexadecimal digits, so other letters are only likely if they occur in names.
    let names = page.iter().filter_map(|key| key.get(varies..)?.split(|c: char| !c.is_ascii_alphanumeric()).next());
    let letters: BTreeSet<char> = names.flat_map(str::chars).collect();
    let highest = |c: char, class: RangeInclusive<char>| letters.range(class).last().map_or(c, |highest| c.max(*highest));
    let mut sets = vec![];
    // What the keys of the current set have in common.
    let mut common = prefix.len();
    for (at, c) in last.char_indices().filter(|(at, _)| (prefix.len()..=varies).contains(at)) {
        let end = match c {
            '0'..='9' => '9',
            'A'..='Z' if at == varies => highest(c, 'A'..='Z'),
            'a'..='z' if at == varies => highest(c, 'a'..='z'),
            _ if at == varies => c,
            _ => continue,
        };
        sets.extend((c..=end).skip(1).map(|next| Keys { prefix: format!("{}{next}", &last[..at]), after: None }));
        // Everything after these. No key has the highest character.
        sets.push(Keys { prefix: last[..common].into(), after: Some(format!("{}{end}{}", &last[..at], char::MAX)) });
        common = at + c.len_utf8();
    }
    sets.push(Keys { prefix: last[..common].into(), after: Some(last.into()) });
    sets
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lists keys like S3 does, and returns the prefixes and the number of requests.
    fn list(all: &BTreeSet<String>, prefix: &str, page: usize) -> (Vec<String>, usize) {
        let (mut listed, mut requests) = (vec![], 0);
        let mut sets = vec![Keys { prefix: prefix.into(), after: None }];
        while let Some(Keys { prefix, after }) = sets.pop() {
            let mut keys = all.iter().filter(|key| key.starts_with(&prefix) && after.as_ref().is_none_or(|after| *key > after));
            let found: Vec<&str> = keys.by_ref().take(page).map(|key| &key[..]).collect();
            if keys.next().is_some() {
                sets.extend(rest(&found, &prefix));
            }
            listed.extend(found.into_iter().map(String::from));
            requests += 1;
        }
        (listed, requests)
    }

    #[test]
    fn every_key_is_listed_once() {
        let numbers = |n: usize, name: fn(usize) -> String| (0..n).map(name).collect::<BTreeSet<_>>();
        let hash = |i: usize| (i as u64).wrapping_mul(0x9e3779b97f4a7c15);
        // The most requests that each should take, with 10 keys per page.
        for (keys, most) in [
            (numbers(10, |i| format!("a/{i}")), 1),
            (numbers(5000, |i| format!("a/part-{i:05}.parquet")), 2 * 500 + 100),
            (numbers(5000, |i| format!("a/{i}")), 2000),
            (numbers(3000, |i| format!("a/year={}/month={:02}/{:02}.parquet", 2000 + i / 360, i / 30 % 12 + 1, i % 30)), 1500),
            ((0..3000).map(|i| format!("a/{:016x}", hash(i))).collect(), 3000),
            ((0..3000).map(|i| ["é", "Z", "z", "-", "a/", "", "9", "\u{ffff}"].map(|c| c.repeat(i % 7)).concat() + &hash(i).to_string()).collect(), 5000),
        ] {
            for prefix in ["", "a/", "a/part-0"] {
                let (mut listed, requests) = list(&keys, prefix, 10);
                listed.sort();
                assert!(keys.iter().filter(|key| key.starts_with(prefix)).eq(&listed));
                assert!(requests <= most, "{requests} requests for {}, ...", keys.first().unwrap());
            }
        }
    }

    #[test]
    fn splits_the_rest() {
        let prefixes = |page: &[&str], prefix| {
            let sets = rest(page, prefix);
            sets.into_iter().filter(|set| set.after.is_none()).map(|set| set.prefix).collect::<Vec<_>>()
        };
        let digits = |prefix: &str, from: u32| (from..10).map(|d| format!("{prefix}{d}")).collect::<Vec<_>>();
        let page = ["a/part-0100", "a/part-0125", "a/part-0169"];
        assert_eq!(prefixes(&page, "a/"), [digits("a/part-", 1), digits("a/part-0", 2), digits("a/part-01", 7)].concat());
        assert_eq!(prefixes(&page, "a/part-01"), digits("a/part-01", 7));
        // Letters up to `f`.
        assert_eq!(prefixes(&["0a", "0bf.parquet", "0d.parquet"], "0"), ["0e", "0f"]);
        assert_eq!(prefixes(&["a", "é"], ""), [""; 0]);
    }
}
