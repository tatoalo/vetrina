use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::de::{self, Deserialize, Deserializer};

use super::Season;
use super::mdblist::{List, ListRef};
use crate::jellyfin::Item;
use crate::model::{ItemId, ItemKind, ProviderIds};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Title {
    name: String,
    year: Option<i32>,
}

#[derive(Debug)]
pub struct Entry {
    id: ItemId,
    kind: ItemKind,
    name: String,
    original: Option<String>,
    year: Option<i32>,
    tags: Vec<String>,
    ids: ProviderIds,
}

impl Title {
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let dated = text
            .strip_suffix(')')
            .and_then(|rest| rest.rsplit_once('('))
            .and_then(|(name, year)| {
                let name = name.trim();
                let digits = year.len() == 4 && year.bytes().all(|b| b.is_ascii_digit());
                let year: i32 = year.parse().ok().filter(|_| digits)?;
                (!name.is_empty()).then_some((name, Some(year)))
            });
        let (name, year) = dated.unwrap_or((text, None));
        if name.is_empty() {
            return Err("a title must not be empty".into());
        }
        Ok(Self {
            name: name.to_lowercase(),
            year,
        })
    }

    fn matches(&self, entry: &Entry) -> bool {
        self.year.is_none_or(|year| entry.year == Some(year))
            && (entry.name == self.name || entry.original.as_deref() == Some(self.name.as_str()))
    }
}

impl<'de> Deserialize<'de> for Title {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

impl Entry {
    pub fn new(item: Item) -> Self {
        let mut ids = item.provider_ids;
        ids.imdb = ids
            .imdb
            .map(|imdb| imdb.trim().to_ascii_lowercase())
            .filter(|imdb| !imdb.is_empty());
        Self {
            id: item.id,
            kind: item.kind,
            name: item.name.trim().to_lowercase(),
            original: item.original_title.map(|title| title.trim().to_lowercase()),
            year: item.production_year,
            tags: item
                .tags
                .iter()
                .map(|tag| tag.trim().to_lowercase())
                .collect(),
            ids,
        }
    }
}

pub struct Matcher<'a> {
    season: &'a Season,
    lists: Vec<&'a List>,
    tags: HashSet<String>,
    chosen: HashSet<ItemId>,
}

impl<'a> Matcher<'a> {
    pub fn new(
        season: &'a Season,
        lists: &'a BTreeMap<ListRef, List>,
        chosen: HashSet<ItemId>,
    ) -> Result<Self, String> {
        let lists = season
            .lists
            .iter()
            .map(|list| {
                lists
                    .get(list)
                    .ok_or_else(|| format!("MDBList list {list} has no usable data"))
            })
            .collect::<Result<_, _>>()?;
        let tags = season
            .tags
            .iter()
            .map(|tag| tag.trim().to_lowercase())
            .collect();
        Ok(Self {
            season,
            lists,
            tags,
            chosen,
        })
    }

    pub fn members(&self, library: &[Entry]) -> BTreeSet<ItemId> {
        library
            .iter()
            .filter(|entry| !self.season.exclude.iter().any(|title| title.matches(entry)))
            .filter(|entry| {
                self.chosen.contains(&entry.id)
                    || entry.tags.iter().any(|tag| self.tags.contains(tag))
                    || self.season.include.iter().any(|title| title.matches(entry))
                    || self
                        .lists
                        .iter()
                        .any(|list| list.matches(entry.kind, &entry.ids))
            })
            .map(|entry| entry.id)
            .collect()
    }
}
