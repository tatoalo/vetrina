use std::time::Duration;

use jiff::Timestamp;
use serde::de::DeserializeOwned;
use tracing::{error, info, warn};

use super::types::{CreatedCollection, DirectoryEntry, Listed, QueryResult};
use super::{Client, Error, ItemSummary, Mutation, Query, Refusal, decode};
use crate::http::Retry;
use crate::model::{CollectionId, ItemId, ItemKind};

const MEMBER_BATCH: usize = 100;
const DELETE_ATTEMPTS: u32 = 3;
const DELETE_SETTLE: Duration = Duration::from_secs(1);
const FOLDER_SUFFIX: &str = " [boxset]";
const REVIVE_ATTEMPTS: u32 = 2;
const CLOCK_SLACK: Duration = Duration::from_secs(1);
#[cfg(not(test))]
const SAVE_SETTLE: Duration = Duration::from_secs(3);
#[cfg(test)]
const SAVE_SETTLE: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collection {
    pub id: CollectionId,
    pub name: String,
    pub owned: bool,
}

impl Client {
    pub async fn collections(&self) -> Result<Vec<Collection>, Error> {
        let listed = self.boxsets().await?;
        if !self.is_dry_run() {
            self.inner.owned.reconcile(&listed)?;
        }
        Ok(listed
            .into_iter()
            .map(|listed| Collection {
                id: CollectionId::new(listed.id),
                owned: self
                    .inner
                    .owned
                    .matches(listed.id, listed.date_created, self.scope()),
                name: listed.name,
            })
            .collect())
    }

    pub(super) async fn boxsets(&self) -> Result<Vec<Listed>, Error> {
        let query = Query::new()
            .with("includeItemTypes", ItemKind::BoxSet)
            .with("recursive", true)
            .with("fields", "Path,DateCreated")
            .with("sortBy", "SortName");
        let mut listed: Vec<Listed> = self.all_pages(query).await?;
        listed.retain(|listed| listed.kind == ItemKind::BoxSet);
        Ok(listed)
    }

    pub async fn collection_members(&self, id: CollectionId) -> Result<Vec<ItemSummary>, Error> {
        if self.is_dry_run() && id.is_placeholder() {
            return Ok(Vec::new());
        }
        let user = self.user().await?;
        self.all_pages(Query::new().with("parentId", id).with("userId", user))
            .await
    }

    pub async fn create_collection(
        &self,
        name: &str,
        members: &[ItemId],
    ) -> Result<CollectionId, Error> {
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::Unsupported("collection names must not be empty"));
        }
        let existing = self.boxsets().await?;
        if !self.is_dry_run() {
            self.inner.owned.reconcile(&existing)?;
        }
        let folder = folder_key(name);
        if existing.iter().any(|listed| {
            listed.name.trim().eq_ignore_ascii_case(name)
                || listed.path.as_deref().map(folder_of_path) == Some(folder.clone())
        }) {
            return Err(Refusal::NameTaken {
                name: name.to_owned(),
            }
            .into());
        }
        self.ensure_writable(members).await?;
        if !self.is_dry_run() {
            self.inner.owned.begin(&folder, self.scope())?;
        }
        let (first, rest) = members.split_at(members.len().min(MEMBER_BATCH));
        let query = Query::new().with("name", name).list("ids", first);
        let created = self
            .mutate(
                format!(
                    "create the collection \"{name}\" with {} items",
                    members.len()
                ),
                Mutation::post("/Collections", query).retry(Retry::UnlessSent),
            )
            .await?;
        let id = match created {
            Some(fetched) => {
                let created: CreatedCollection = decode("/Collections", &fetched.body)?;
                self.touch(created.id);
                if existing.iter().any(|listed| listed.id == created.id) {
                    self.inner.owned.abandon(&folder, self.scope())?;
                    error!(
                        id = %created.id,
                        name,
                        "Jellyfin reused an existing collection for a new one; it is not taken over"
                    );
                    return Err(Error::Collided {
                        id: created.id,
                        name: name.to_owned(),
                    });
                }
                let item = self.item(created.id).await?;
                let at =
                    item.as_ref()
                        .and_then(|item| item.date_created)
                        .ok_or(Error::Unsupported(
                            "Jellyfin did not report when the new collection was created",
                        ))?;
                self.inner.owned.commit(
                    &folder,
                    self.scope(),
                    created.id,
                    at,
                    item.and_then(|item| item.path),
                )?;
                CollectionId::new(created.id)
            }
            None => CollectionId::new(self.next_placeholder()),
        };
        self.add_members(id, rest).await?;
        Ok(id)
    }

    pub async fn add_to_collection(
        &self,
        id: CollectionId,
        members: &[ItemId],
    ) -> Result<(), Error> {
        self.ensure_owned(id).await?;
        self.ensure_writable(members).await?;
        self.add_members(id, members).await
    }

    pub async fn remove_from_collection(
        &self,
        id: CollectionId,
        members: &[ItemId],
    ) -> Result<(), Error> {
        self.ensure_owned(id).await?;
        for batch in members.chunks(MEMBER_BATCH) {
            self.touch(id.item_id());
            self.mutate(
                format!("remove {} items from the collection {id}", batch.len()),
                Mutation::delete(
                    format!("/Collections/{id}/Items"),
                    Query::new().list("ids", batch),
                ),
            )
            .await?;
        }
        Ok(())
    }

    pub async fn delete_collection(&self, id: CollectionId) -> Result<(), Error> {
        let item_id = id.item_id();
        if self.is_dry_run() && item_id.is_placeholder() {
            info!(dry_run = true, "would delete the collection {id}");
            return Ok(());
        }
        let Some(item) = self.item(item_id).await? else {
            if let Some(path) = self.inner.owned.path_of(item_id)
                && self.folder_exists(&path).await?
            {
                return Err(Error::Lingering { id: item_id, path });
            }
            info!("the collection {id} is already gone");
            if !self.is_dry_run() {
                self.inner.owned.remove(item_id)?;
            }
            return Ok(());
        };
        if item.kind != ItemKind::BoxSet {
            return Err(Refusal::NotACollection {
                id: item_id,
                kind: item.kind,
            }
            .into());
        }
        if !self.owns_item(&item) {
            return Err(Refusal::NotOwned {
                id: item_id,
                name: item.name,
            }
            .into());
        }
        let mut attempt = 0;
        let mut revived = 0;
        loop {
            self.settle(item_id, item.date_created).await;
            let deleted = self
                .mutate(
                    format!("delete the collection \"{}\" ({id})", item.name),
                    Mutation::delete(format!("/Items/{item_id}"), Query::new()),
                )
                .await?;
            if deleted.is_none() {
                return Ok(());
            }
            attempt += 1;
            tokio::time::sleep(DELETE_SETTLE * attempt).await;
            match self.item(item_id).await? {
                None => {
                    let Some(path) = item.path.as_deref() else {
                        self.inner.owned.remove(item_id)?;
                        return Ok(());
                    };
                    if !self.folder_exists(path).await? {
                        self.inner.owned.remove(item_id)?;
                        return Ok(());
                    }
                    if revived == REVIVE_ATTEMPTS {
                        return Err(Error::Lingering {
                            id: item_id,
                            path: path.to_owned(),
                        });
                    }
                    revived += 1;
                    warn!(%id, path, "the collection's folder outlived the delete; recreating it to delete it again");
                    self.revive(item_id, path).await?;
                }
                Some(_) if attempt >= DELETE_ATTEMPTS => {
                    return Err(Error::Unsupported(
                        "Jellyfin kept the collection after repeated deletes",
                    ));
                }
                Some(again) if self.owns_item(&again) => {
                    warn!("the collection {id} came back after a delete; deleting it again");
                }
                Some(again) if again.kind == ItemKind::BoxSet => {
                    return Err(Refusal::NotOwned {
                        id: item_id,
                        name: again.name,
                    }
                    .into());
                }
                Some(again) => {
                    return Err(Refusal::NotACollection {
                        id: item_id,
                        kind: again.kind,
                    }
                    .into());
                }
            }
        }
    }

    async fn settle(&self, id: ItemId, created: Option<Timestamp>) {
        if self.is_dry_run() {
            return;
        }
        let since_touch = self.touched_at(id).map(|at| at.elapsed());
        let since_create = created.map(|created| {
            Duration::try_from(Timestamp::now().duration_since(created))
                .unwrap_or(Duration::ZERO)
                .saturating_sub(CLOCK_SLACK)
        });
        if let Some(elapsed) = since_touch
            .into_iter()
            .chain(since_create)
            .min()
            .filter(|elapsed| *elapsed < SAVE_SETTLE)
        {
            tokio::time::sleep(SAVE_SETTLE - elapsed).await;
        }
    }

    async fn folder_exists(&self, path: &str) -> Result<bool, Error> {
        let folder = path.trim_end_matches(['/', '\\']);
        let Some((parent, _)) = folder.rsplit_once(['/', '\\']) else {
            return Ok(false);
        };
        let query = Query::new()
            .with("path", if parent.is_empty() { "/" } else { parent })
            .with("includeDirectories", true)
            .with("includeFiles", false);
        let entries: Vec<DirectoryEntry> = self
            .get_json("/Environment/DirectoryContents", query)
            .await?;
        Ok(entries
            .iter()
            .any(|entry| entry.path.trim_end_matches(['/', '\\']) == folder))
    }

    async fn revive(&self, id: ItemId, path: &str) -> Result<(), Error> {
        let name = folder_name(path);
        let revived = self
            .mutate(
                format!("recreate the collection folder {path} to delete it"),
                Mutation::post("/Collections", Query::new().with("name", name))
                    .retry(Retry::UnlessSent),
            )
            .await?;
        if let Some(fetched) = revived {
            let created: CreatedCollection = decode("/Collections", &fetched.body)?;
            self.touch(created.id);
            if created.id != id {
                error!(
                    expected = %id,
                    created = %created.id,
                    path,
                    "recreating a leftover collection folder made a different collection"
                );
                return Err(Error::Lingering {
                    id,
                    path: path.to_owned(),
                });
            }
        }
        Ok(())
    }

    async fn add_members(&self, id: CollectionId, members: &[ItemId]) -> Result<(), Error> {
        for batch in members.chunks(MEMBER_BATCH) {
            self.touch(id.item_id());
            self.mutate(
                format!("add {} items to the collection {id}", batch.len()),
                Mutation::post(
                    format!("/Collections/{id}/Items"),
                    Query::new().list("ids", batch),
                ),
            )
            .await?;
        }
        Ok(())
    }

    async fn all_pages<T: DeserializeOwned>(&self, query: Query) -> Result<Vec<T>, Error> {
        let limit = self.page_size();
        let mut summaries = Vec::new();
        loop {
            let page = query
                .clone()
                .with("startIndex", summaries.len())
                .with("limit", limit)
                .with("enableTotalRecordCount", false)
                .with("enableImages", false)
                .with("enableUserData", false);
            let result: QueryResult<T> = self.get_json("/Items", page).await?;
            let received = result.items.len();
            summaries.extend(result.items);
            if u32::try_from(received).unwrap_or(u32::MAX) < limit {
                return Ok(summaries);
            }
        }
    }
}

fn folder_key(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c < ' ' || "\"<>|:*?\\/".contains(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub(super) fn folder_of_path(path: &str) -> String {
    folder_key(folder_name(path))
}

fn folder_name(path: &str) -> &str {
    let folder = path
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default();
    match folder.len().checked_sub(FOLDER_SUFFIX.len()) {
        Some(cut)
            if folder.is_char_boundary(cut)
                && folder[cut..].eq_ignore_ascii_case(FOLDER_SUFFIX) =>
        {
            &folder[..cut]
        }
        _ => folder,
    }
}
