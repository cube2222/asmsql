//! Finds the files that match a URL, one page of a listing after the other. So a query can start with the first ones, and nobody has to list a million files for ten rows.
//!
//! If a query only needs some folders, only these are listed:
//!
//! ```text
//! events/year=*/month=*/*.csv     with year = 2024 AND month > 10
//!
//! events/                         year=2022/ year=2023/ year=2024/
//! events/year=2024/               month=1/ ... month=12/
//! events/year=2024/month=11/      all files, and at the same time those in month=12/
//! ```

use super::{Object, S3File, bucket::Bucket, invalid, list::{self, Listing}};
use crate::{Error, Result, storage::Storage};
use futures_util::future::try_join_all;
use glob::{MatchOptions, Pattern};
use std::sync::{Arc, OnceLock};

const OPTIONS: MatchOptions = MatchOptions { case_sensitive: true, require_literal_separator: true, require_literal_leading_dot: false };

pub struct Search {
    url: String,
    bucket: Arc<Bucket>,
    /// What comes after the bucket.
    key: String,
    /// `None` if it stands for a single file.
    pattern: Option<Pattern>,
    listing: Listing,
    /// Whether that file was returned already.
    is_over: bool,
    /// The folders for the first wildcard, if somebody has looked at them.
    folders: Option<Vec<String>>,
}

fn wildcard(path: &str) -> Option<usize> {
    path.find(['*', '?', '['])
}

impl Search {
    pub(super) fn new(url: &str, bucket: Arc<Bucket>, key: &str) -> Result<Search> {
        let wildcard = wildcard(key);
        let pattern = wildcard.map(|_| Pattern::new(key).map_err(|_| invalid(url))).transpose()?;
        let listing = Listing::new(bucket.clone(), wildcard.map(|wildcard| key[..wildcard].to_string()));
        Ok(Search { url: url.into(), bucket, key: key.into(), pattern, listing, is_over: false, folders: None })
    }

    /// See [`Listing::hurry`].
    pub fn hurry(&mut self) {
        self.listing.hurry();
    }

    /// See [`Listing::look_ahead`].
    pub fn look_ahead(&mut self) {
        self.listing.look_ahead();
    }

    /// Whether there are certainly no other files.
    pub fn is_over(&self) -> bool {
        if self.pattern.is_none() { self.is_over } else { self.listing.is_over() }
    }

    fn file(&self, key: String, size: Option<u64>, etag: OnceLock<String>) -> Arc<dyn Storage> {
        Arc::new(S3File(Arc::new(Object { bucket: self.bucket.clone(), key, size, etag })))
    }

    /// Some more files, which can also be none. The first page has the first files by their names. `None` after all of them. If nobody waits for this until it's done, nothing gets lost.
    pub async fn next(&mut self) -> Result<Option<Vec<Arc<dyn Storage>>>> {
        let Some(pattern) = &self.pattern else {
            // Its size is part of the answer to the first request.
            return Ok((!std::mem::replace(&mut self.is_over, true)).then(|| vec![self.file(self.key.clone(), None, OnceLock::new())]));
        };
        let page = self.listing.next().await.map_err(|source| Error::Io { name: self.url.clone(), source })?;
        let matching = page.map(|page| page.into_iter().filter(|object| pattern.matches_with(&object.key, OPTIONS)));
        Ok(matching.map(|objects| objects.map(|object| self.file(object.key, Some(object.size), object.etag.into())).collect()))
    }

    /// Whether [`Self::only_folders`] is possible: if there are wildcards for folders, and it's known how deep they are.
    pub fn has_folders(&self) -> bool {
        self.key.rsplit_once('/').is_some_and(|(folders, _)| wildcard(folders).is_some()) && !self.key.contains("**")
    }

    /// Already looks for the first folders, which [`Self::only_folders`] needs in any case.
    pub async fn find_first_folders(&mut self) -> Result<()> {
        if self.has_folders() && self.folders.is_none() {
            let parts: Vec<&str> = self.key.split_inclusive('/').collect();
            let number = parts.iter().position(|part| wildcard(part).is_some()).expect("there are wildcards for folders");
            let prefix = parts[..number].concat() + &parts[number][..wildcard(parts[number]).unwrap_or(0)];
            let found = list::folders(self.bucket.clone(), prefix).await;
            self.folders = Some(found.map_err(|source| Error::Io { name: self.url.clone(), source })?);
        }
        Ok(())
    }

    /// Starts again, and only looks into folders that are needed. `are_needed` says that for some of them that are equally deep, given how their names start: `s3://bucket/events/year=2024/`.
    pub async fn only_folders(&mut self, mut are_needed: impl FnMut(&[String]) -> Vec<bool>) -> Result<()> {
        let parts: Vec<&str> = self.key.split_inclusive('/').collect();
        let mut folders = vec![String::new()];
        for (number, part) in parts.iter().enumerate() {
            let Some(wildcard) = wildcard(part) else {
                folders.iter_mut().for_each(|folder| *folder += part);
                continue;
            };
            folders.iter_mut().for_each(|folder| *folder += &part[..wildcard]);
            if number == parts.len() - 1 {
                break;
            }
            let pattern = Pattern::new(&parts[..=number].concat()).map_err(|_| invalid(&self.url))?;
            let mut found = match self.folders.take() {
                Some(first) => first,
                None => {
                    let found = try_join_all(folders.into_iter().map(|prefix| list::folders(self.bucket.clone(), prefix)));
                    found.await.map_err(|source| Error::Io { name: self.url.clone(), source })?.concat()
                }
            };
            found.retain(|folder| pattern.matches_with(folder, OPTIONS));
            let names: Vec<String> = found.iter().map(|folder| format!("s3://{}/{folder}", self.bucket.name)).collect();
            folders = found.into_iter().zip(are_needed(&names)).filter_map(|(folder, is_needed)| is_needed.then_some(folder)).collect();
        }
        self.listing = Listing::new(self.bucket.clone(), folders);
        Ok(())
    }
}
