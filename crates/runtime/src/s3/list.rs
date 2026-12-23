//! Lists the objects in a bucket.
//!
//! S3 returns at most 1000 keys at once, in order, and a page can only be requested by the key before it.
//! To avoid doing that one page after the other, the keys after the first page are split into ranges,
//! which are listed at the same time, and split again if they turn out to be large. The ranges are based
//! on a guess of what the keys look like. If it's wrong, that only costs a few requests, because every key
//! belongs to exactly one range.

use super::bucket::Bucket;
use serde::Deserialize;
use std::{collections::BTreeSet, io, ops::ControlFlow, sync::Arc};
use tokio::task::JoinSet;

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

/// Keys after the first one, up to and including the second.
#[derive(Clone, Debug, Default, PartialEq)]
struct Keys {
    after: Option<String>,
    until: Option<String>,
}

/// Calls the function with all objects whose keys start with the prefix, in any order.
pub async fn list(bucket: &Arc<Bucket>, prefix: &str, mut found: impl FnMut(Object) -> ControlFlow<()>) -> io::Result<()> {
    let mut listing = JoinSet::new();
    let mut ranges = vec![Keys::default()];
    loop {
        for keys in ranges.drain(..) {
            listing.spawn(list_page(bucket.clone(), prefix.to_string(), keys));
        }
        let Some(page) = listing.join_next().await else { return Ok(()) };
        let (keys, mut page) = page.expect("listing doesn't panic")?;
        let listed = page.contents.len();
        page.contents.retain(|object| keys.until.as_ref().is_none_or(|until| object.key <= *until));
        if page.is_truncated && page.contents.len() == listed {
            ranges = rest(&page.contents, prefix.len(), keys.until);
        }
        if page.contents.into_iter().try_for_each(&mut found).is_break() {
            return Ok(());
        }
    }
}

async fn list_page(bucket: Arc<Bucket>, prefix: String, keys: Keys) -> io::Result<(Keys, Page)> {
    let mut query = vec![("list-type", "2"), ("prefix", &prefix[..])];
    // Signatures need the names in order.
    query.extend(keys.after.as_ref().map(|after| ("start-after", &after[..])));
    let xml = bucket.list(&query).await?;
    let page = quick_xml::de::from_reader(&xml[..]).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok((keys, page))
}

/// Splits the keys that come after a page, up to `until`. All of them start with the same `prefix` bytes.
///
/// If a page has the keys from `part-0000` to `part-0999`, then others probably start with `part-1` to
/// `part-9`. The same can be true for digits further to the front, such as those of a date.
fn rest(page: &[Object], prefix: usize, until: Option<String>) -> Vec<Keys> {
    let (first, last) = (&page[0].key, &page[page.len() - 1].key);
    let varies = first.char_indices().zip(last.chars()).find(|((_, a), b)| a != b).map_or(first.len(), |((at, _), _)| at);
    let mut bounds = vec![];
    // The further to the back, the smaller are the keys.
    for (at, c) in last.char_indices().rev().filter(|(at, _)| (prefix..=varies).contains(at)) {
        let seen: BTreeSet<char> = page.iter().filter_map(|object| object.key.get(at..)?.chars().next()).collect();
        let classes = [('0'..='9', true), ('A'..='Z', at == varies), ('a'..='z', at == varies)];
        let likely = classes.into_iter().filter(|(class, wanted)| *wanted && seen.iter().any(|c| class.contains(c)));
        bounds.extend(likely.flat_map(|(class, _)| class).filter(|next| *next > c).map(|next| format!("{}{next}", &last[..at])));
    }
    bounds.retain(|bound| until.as_ref().is_none_or(|until| bound < until));
    let ends: Vec<Option<String>> = bounds.into_iter().map(Some).chain([until]).collect();
    let starts = [Some(last.clone())].into_iter().chain(ends.iter().cloned());
    starts.zip(ends.iter().cloned()).map(|(after, until)| Keys { after, until }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(key: &str) -> Object {
        Object { key: key.into(), size: 1, etag: String::new() }
    }

    fn bounds(first: &str, last: &str, prefix: &str, until: Option<&str>) -> Vec<String> {
        let ranges = rest(&[object(first), object(last)], prefix.len(), until.map(String::from));
        assert_eq!(ranges[0].after.as_deref(), Some(last));
        assert_eq!(ranges.last().unwrap().until.as_deref(), until);
        assert!(ranges.windows(2).all(|pair| pair[0].until == pair[1].after));
        assert!(ranges.iter().all(|range| range.until.is_none() || range.after < range.until));
        ranges[1..].iter().map(|range| range.after.clone().unwrap()).collect()
    }

    #[test]
    fn splits_the_rest() {
        let digits = |prefix: &str, from: u32| (from..10).map(|d| format!("{prefix}{d}")).collect::<Vec<_>>();
        let expected = [digits("a/part-00", 7), digits("a/part-0", 1), digits("a/part-", 1)].concat();
        assert_eq!(bounds("a/part-00000", "a/part-00699", "a/", None), expected);
        // Never outside of the range that is split.
        assert_eq!(bounds("a/part-00000", "a/part-00699", "a/", Some("a/part-1")), [digits("a/part-00", 7), digits("a/part-0", 1)].concat());
        assert_eq!(bounds("a/part-00000", "a/part-00699", "a/part-0", None), [digits("a/part-00", 7), digits("a/part-0", 1)].concat());
        // Random names, and dates in directories.
        assert_eq!(bounds("0a", "wb", "", None), ["x", "y", "z"]);
        let expected = [digits("month=01/day=1", 6), digits("month=01/day=", 2), digits("month=0", 2), digits("month=", 1)].concat();
        assert_eq!(bounds("month=01/day=11/x", "month=01/day=15/x", "", None), expected);
        // Nothing to go by.
        assert_eq!(bounds("-", "é", "", None), [""; 0]);
        assert_eq!(bounds("ü1", "ü8", "", None), ["ü9"]);
    }
}
