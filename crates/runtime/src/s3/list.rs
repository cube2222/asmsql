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
    collections::{BTreeSet, VecDeque},
    io,
    ops::RangeInclusive,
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
    #[serde(default)]
    common_prefixes: Vec<Folder>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Folder {
    prefix: String,
}

/// All keys that start with `prefix` and are larger than `after`.
#[derive(Clone, Debug, PartialEq)]
struct Keys {
    prefix: String,
    after: Option<String>,
}

/// All objects whose keys start with some prefixes. Dropping it stops all requests.
pub struct Listing {
    bucket: Arc<Bucket>,
    /// What wasn't requested yet, and how many keys to ask for at most.
    waiting: VecDeque<(Keys, Option<&'static str>)>,
    running: JoinSet<io::Result<(Keys, Page)>>,
    /// How many requests may run at the same time.
    at_once: usize,
}

impl Listing {
    /// It starts with a single request, and with every page that somebody asks for, there can be twice as many.
    pub fn new(bucket: Arc<Bucket>, prefixes: impl IntoIterator<Item = String>) -> Listing {
        let waiting = prefixes.into_iter().map(|prefix| (Keys { prefix, after: None }, Some(FIRST_PAGE))).collect();
        Listing { bucket, waiting, running: JoinSet::new(), at_once: 1 }
    }

    /// From now on, it requests everything as soon as possible, because all of it is needed.
    pub fn hurry(&mut self) {
        self.at_once = usize::MAX;
        self.request();
    }

    /// Requests the next pages, although nobody waits for them yet.
    pub fn look_ahead(&mut self) {
        self.request();
    }

    fn request(&mut self) {
        while self.running.len() < self.at_once
            && let Some((keys, most)) = self.waiting.pop_front()
        {
            self.running.spawn(list_page(self.bucket.clone(), keys, most));
        }
    }

    pub fn is_over(&self) -> bool {
        self.waiting.is_empty() && self.running.is_empty()
    }

    /// The next page, in any order. `None` if there's nothing left. If nobody waits for this until it's done, nothing gets lost.
    pub async fn next(&mut self) -> io::Result<Option<Vec<Object>>> {
        self.request();
        let Some(page) = self.running.join_next().await else { return Ok(None) };
        let (keys, page) = page.expect("listing doesn't panic")?;
        if page.is_truncated {
            let listed: Vec<&str> = page.contents.iter().map(|object| &object.key[..]).collect();
            self.waiting.extend(rest(&listed, &keys.prefix).into_iter().map(|keys| (keys, None)));
            // Queries that stop early often need the first files.
            self.waiting.make_contiguous().sort_by(|(a, _), (b, _)| a.after.as_ref().unwrap_or(&a.prefix).cmp(b.after.as_ref().unwrap_or(&b.prefix)));
        }
        self.at_once = self.at_once.saturating_mul(2);
        // Nobody has to ask for the next ones first if all of them are needed.
        if self.at_once == usize::MAX {
            self.request();
        }
        Ok(Some(page.contents))
    }
}

async fn list_page(bucket: Arc<Bucket>, keys: Keys, most: Option<&str>) -> io::Result<(Keys, Page)> {
    // Signatures need the names in order.
    let mut query = vec![("list-type", "2")];
    query.extend(most.map(|most| ("max-keys", most)));
    query.push(("prefix", &keys.prefix));
    query.extend(keys.after.as_ref().map(|after| ("start-after", &after[..])));
    let page = parsed(&bucket.list(&query).await?)?;
    Ok((keys, page))
}

fn parsed(xml: &[u8]) -> io::Result<Page> {
    quick_xml::de::from_reader(xml).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// All folders whose names start with a prefix, with the slash at their end.
pub async fn folders(bucket: Arc<Bucket>, prefix: String) -> io::Result<Vec<String>> {
    let (mut all, mut after): (Vec<String>, Option<String>) = (vec![], None);
    loop {
        let mut query = vec![("delimiter", "/"), ("list-type", "2"), ("prefix", &prefix[..])];
        query.extend(after.as_ref().map(|after| ("start-after", &after[..])));
        let Page { is_truncated, contents, common_prefixes } = parsed(&bucket.list(&query).await?)?;
        // A page can end with a folder or with a file. No key in a folder has the highest character.
        let last = common_prefixes.last().map(|folder| format!("{}{}", folder.prefix, char::MAX));
        after = last.max(contents.last().map(|object| object.key.clone()));
        all.extend(common_prefixes.into_iter().map(|folder| folder.prefix));
        if !is_truncated {
            return Ok(all);
        }
    }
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
