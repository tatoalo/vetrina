use std::fmt;

use super::types::QueryResult;
use super::{Client, Error, Item, LOOKUP_BATCH, Library, Query};
use crate::model::{ItemId, ItemKind, LibraryItem};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemField {
    ProviderIds,
    Tags,
    Genres,
    Overview,
    OriginalTitle,
    Lock,
}

impl ItemField {
    pub const ALL: &'static [Self] = &[
        Self::ProviderIds,
        Self::Tags,
        Self::Genres,
        Self::Overview,
        Self::OriginalTitle,
        Self::Lock,
    ];

    const fn api_name(self) -> &'static str {
        match self {
            Self::ProviderIds => "ProviderIds",
            Self::Tags => "Tags",
            Self::Genres => "Genres",
            Self::Overview => "Overview",
            Self::OriginalTitle => "OriginalTitle",
            Self::Lock => "Settings",
        }
    }
}

impl fmt::Display for ItemField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.api_name())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_start: Option<u32>,
}

impl Client {
    pub async fn items_page(
        &self,
        library: &Library,
        kinds: &[ItemKind],
        fields: &[ItemField],
        start: u32,
    ) -> Result<Page<LibraryItem>, Error> {
        let limit = self.page_size();
        let query = library_query(library, kinds)?
            .list(
                "fields",
                fields.iter().map(|field| field.api_name()).chain(["Path"]),
            )
            .with("sortBy", "SortName")
            .with("sortOrder", "Ascending")
            .with("startIndex", start)
            .with("limit", limit)
            .with("enableTotalRecordCount", false);
        let result: QueryResult<Item> = self.get_json("/Items", query).await?;
        let received = u32::try_from(result.items.len()).unwrap_or(u32::MAX);
        let next_start = (received >= limit).then(|| start.saturating_add(received));
        let items = result
            .items
            .into_iter()
            .filter(|item| {
                kinds.contains(&item.kind)
                    && self
                        .library_of_item(item)
                        .is_some_and(|found| found.id == library.id)
            })
            .map(|item| item.into_library_item(library.shared_name()))
            .collect();
        Ok(Page { items, next_start })
    }

    pub async fn count(&self, library: &Library, kinds: &[ItemKind]) -> Result<u32, Error> {
        if library.nested {
            let mut total = 0u32;
            let mut start = 0;
            loop {
                let page = self.items_page(library, kinds, &[], start).await?;
                total = total.saturating_add(u32::try_from(page.items.len()).unwrap_or(u32::MAX));
                match page.next_start {
                    Some(next) => start = next,
                    None => return Ok(total),
                }
            }
        }
        let query = library_query(library, kinds)?
            .with("limit", 0)
            .with("enableTotalRecordCount", true)
            .with("enableImages", false);
        let result: QueryResult<serde::de::IgnoredAny> = self.get_json("/Items", query).await?;
        Ok(result.total_record_count)
    }

    pub async fn item(&self, id: ItemId) -> Result<Option<Item>, Error> {
        Ok(self
            .lookup(&[id], ItemField::ALL)
            .await?
            .into_iter()
            .find(|item| item.id == id))
    }

    pub async fn library_item(&self, id: ItemId) -> Result<Option<LibraryItem>, Error> {
        Ok(self.library_items(&[id]).await?.pop())
    }

    pub async fn library_items(&self, ids: &[ItemId]) -> Result<Vec<LibraryItem>, Error> {
        let mut found = Vec::with_capacity(ids.len());
        for batch in ids.chunks(LOOKUP_BATCH) {
            for item in self.lookup(batch, ItemField::ALL).await? {
                if let Some(library) = self.library_of_item(&item) {
                    let library = library.shared_name();
                    found.push(item.into_library_item(library));
                }
            }
        }
        Ok(found)
    }

    pub(super) async fn lookup(
        &self,
        ids: &[ItemId],
        fields: &[ItemField],
    ) -> Result<Vec<Item>, Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let query = Query::new()
            .list("ids", ids)
            .list(
                "fields",
                fields
                    .iter()
                    .map(|field| field.api_name())
                    .chain(["Path", "DateCreated"]),
            )
            .with("enableTotalRecordCount", false)
            .with("enableUserData", false);
        let result: QueryResult<Item> = self.get_json("/Items", query).await?;
        Ok(result.items)
    }
}

fn library_query(library: &Library, kinds: &[ItemKind]) -> Result<Query, Error> {
    if kinds.is_empty() {
        return Err(Error::Unsupported(
            "a library listing needs at least one item kind",
        ));
    }
    if kinds
        .iter()
        .any(|kind| matches!(kind, ItemKind::BoxSet | ItemKind::Other))
    {
        return Err(Error::Unsupported(
            "collections are listed with collections(), not per library",
        ));
    }
    Ok(Query::new()
        .with("parentId", library.id())
        .with("recursive", true)
        .with("collapseBoxSetItems", false)
        .list("includeItemTypes", kinds.iter().map(|kind| kind.as_str()))
        .with("excludeLocationTypes", "Virtual")
        .with("enableUserData", false))
}
