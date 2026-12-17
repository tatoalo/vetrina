mod mdblist;
mod members;
#[cfg(test)]
mod tests;
mod window;

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;

use jiff::civil::Date;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::jellyfin::{Client, Collection, Error, Item, Query, Refusal};
use crate::job::{Context, JobSpec};
use crate::model::{CollectionId, ItemId, ItemKind, SeasonKey};
use crate::report::{Change, Report, describe};
use crate::schedule::Schedule;
use crate::state::StateError;
use crate::verdicts::Verdicts;

pub use mdblist::ListRef;
pub use members::Title;
pub use window::Window;

use members::{Entry, Matcher};

const COLLECTIONS_FILE: &str = "seasons/collections.json";

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub schedule: Schedule,
    #[serde(deserialize_with = "confidence")]
    pub min_confidence: f32,
    pub min_items: NonZeroUsize,
    pub list_cache_hours: u32,
    pub season: Vec<Season>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Season {
    pub key: SeasonKey,
    pub name: String,
    pub hint: Option<String>,
    #[serde(default)]
    pub window: Option<Window>,
    #[serde(default)]
    pub lists: Vec<ListRef>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub include: Vec<Title>,
    #[serde(default)]
    pub exclude: Vec<Title>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            schedule: Schedule::parse("0 5 * * *").expect("default seasons schedule"),
            min_confidence: 0.7,
            min_items: NonZeroUsize::new(3).expect("nonzero"),
            list_cache_hours: 24,
            season: Vec::new(),
        }
    }
}

impl Season {
    pub fn is_active(&self, today: Date) -> bool {
        self.window.is_some_and(|window| window.contains(today))
    }
}

pub fn jobs(config: &Config) -> Vec<JobSpec> {
    vec![JobSpec::new("seasons", &config.schedule, sync)]
}

async fn sync(ctx: &Context) -> anyhow::Result<Report> {
    run(ctx, mdblist::API).await
}

#[derive(Deserialize)]
struct Items {
    #[serde(rename = "Items", default)]
    items: Vec<Item>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Recorded {
    id: CollectionId,
    name: String,
}

struct Run<'a> {
    ctx: &'a Context,
    config: &'a Config,
    report: Report,
    recorded: BTreeMap<SeasonKey, Recorded>,
    existing: Vec<Collection>,
}

async fn run(ctx: &Context, mdblist_api: &str) -> anyhow::Result<Report> {
    let mut run = Run {
        ctx,
        config: &ctx.config().seasons,
        report: ctx.report(),
        recorded: ctx.state().load(COLLECTIONS_FILE)?,
        existing: Vec::new(),
    };
    if let Err(error) = run.sync(mdblist_api).await {
        run.report.error(describe(&error));
    }
    if ctx.cancelled() {
        run.report.error("stopped early by a shutdown");
    }
    Ok(run.report)
}

impl<'a> Run<'a> {
    async fn sync(&mut self, mdblist_api: &str) -> Result<(), StateError> {
        let ctx: &'a Context = self.ctx;
        let config: &'a Config = self.config;
        let today = ctx.now().date();
        let seasons = &config.season;
        let active: Vec<&Season> = seasons.iter().filter(|s| s.is_active(today)).collect();
        let retired: Vec<(SeasonKey, Recorded)> = self
            .recorded
            .iter()
            .filter(|(key, _)| !active.iter().any(|season| season.key == **key))
            .map(|(key, recorded)| (key.clone(), recorded.clone()))
            .collect();
        for (key, recorded) in retired {
            if ctx.cancelled() {
                return Ok(());
            }
            let reason = if seasons.iter().any(|season| season.key == key) {
                "the season is over"
            } else {
                "the season is no longer configured"
            };
            self.retire(&key, &recorded, reason).await?;
        }
        if active.is_empty() || ctx.cancelled() {
            return Ok(());
        }

        let verdicts = Verdicts::load(ctx.state()).map_err(|error| {
            self.report.error(format_args!(
                "the classifier verdicts cannot be read: {}",
                describe(&error)
            ));
            "the classifier verdicts cannot be read".to_owned()
        });
        let wanted: BTreeSet<&ListRef> = active.iter().flat_map(|s| &s.lists).collect();
        let configured: BTreeSet<&ListRef> = seasons.iter().flat_map(|s| &s.lists).collect();
        let lists = mdblist::lists(
            ctx,
            mdblist_api,
            &wanted,
            &configured,
            config.list_cache_hours,
            &mut self.report,
        )
        .await?;

        let mut ready = Vec::new();
        for season in active {
            let matcher = verdicts
                .as_ref()
                .map_err(Clone::clone)
                .and_then(|verdicts| {
                    let chosen = verdicts
                        .iter()
                        .flat_map(|v| v.confident(&season.key, config.min_confidence))
                        .collect();
                    Matcher::new(season, &lists, chosen)
                });
            match matcher {
                Ok(matcher) => ready.push((season, matcher)),
                Err(reason) => self.report.error(format_args!(
                    "season {}: left unchanged because {reason}",
                    season.key
                )),
            }
        }
        if ready.is_empty() || ctx.cancelled() {
            return Ok(());
        }

        let Some(library) = self.library().await else {
            return Ok(());
        };
        match ctx.jellyfin().collections().await {
            Ok(existing) => self.existing = existing,
            Err(error) => {
                self.report.error(format_args!(
                    "cannot list the collections: {}",
                    describe(&error)
                ));
                return Ok(());
            }
        }
        for (season, matcher) in ready {
            if ctx.cancelled() {
                return Ok(());
            }
            let members = matcher.members(&library);
            self.reconcile(season, &members).await?;
        }
        Ok(())
    }

    async fn library(&mut self) -> Option<Vec<Entry>> {
        let ctx: &'a Context = self.ctx;
        let jellyfin = ctx.jellyfin();
        let limit = jellyfin.page_size();
        let mut library = Vec::new();
        for folder in jellyfin.libraries() {
            let mut start = 0;
            loop {
                if ctx.cancelled() {
                    return None;
                }
                let query = Query::new()
                    .with("parentId", folder.id())
                    .with("recursive", true)
                    .list("includeItemTypes", [ItemKind::Movie, ItemKind::Series])
                    .with("excludeLocationTypes", "Virtual")
                    .with("collapseBoxSetItems", false)
                    .with("fields", "ProviderIds,Tags,OriginalTitle")
                    .with("sortBy", "SortName")
                    .with("sortOrder", "Ascending")
                    .with("startIndex", start)
                    .with("limit", limit)
                    .with("enableTotalRecordCount", false)
                    .with("enableImages", false)
                    .with("enableUserData", false);
                let page: Items = match jellyfin.get_json("/Items", query).await {
                    Ok(page) => page,
                    Err(error) => {
                        self.report.error(format_args!(
                            "cannot read the library {}: {}",
                            folder.name(),
                            describe(&error)
                        ));
                        return None;
                    }
                };
                let received = u32::try_from(page.items.len()).unwrap_or(u32::MAX);
                library.extend(
                    page.items
                        .into_iter()
                        .filter(|item| matches!(item.kind, ItemKind::Movie | ItemKind::Series))
                        .map(Entry::new),
                );
                if received < limit {
                    break;
                }
                start += received;
            }
        }
        Some(library)
    }

    async fn reconcile(
        &mut self,
        season: &Season,
        members: &BTreeSet<ItemId>,
    ) -> Result<(), StateError> {
        let name = season.name.trim();
        let min_items = self.config.min_items.get();
        let enough = members.len() >= min_items;
        if let Some(recorded) = self.recorded.get(&season.key).cloned() {
            if !self.existing.iter().any(|c| c.id == recorded.id) {
                info!(season = %season.key, id = %recorded.id, "the season's collection is gone");
                if let Err(error) = self.ctx.jellyfin().delete_collection(recorded.id).await {
                    self.report.error(format_args!(
                        "season {}: cannot forget the vanished collection \"{}\": {}",
                        season.key,
                        recorded.name,
                        describe(&error)
                    ));
                    return Ok(());
                }
                self.forget(&season.key)?;
            } else if recorded.name != name {
                if self
                    .name_holder(name, Some(recorded.id))
                    .is_some_and(|(_, adoptable)| !adoptable)
                {
                    self.refuse_name(&season.key, name);
                    return Ok(());
                }
                let reason = format!("renamed to \"{name}\"");
                if !self.retire(&season.key, &recorded, &reason).await? {
                    return Ok(());
                }
            } else if !enough {
                let reason = format!("{} members, fewer than {min_items}", members.len());
                self.retire(&season.key, &recorded, &reason).await?;
                return Ok(());
            } else {
                self.update(season, recorded.id, members).await;
                return Ok(());
            }
        }
        if enough {
            self.create(season, members).await
        } else {
            self.report.skip();
            Ok(())
        }
    }

    async fn create(
        &mut self,
        season: &Season,
        members: &BTreeSet<ItemId>,
    ) -> Result<(), StateError> {
        let key = &season.key;
        let name = season.name.trim();
        match self.name_holder(name, None) {
            Some((_, false)) => {
                self.refuse_name(key, name);
                return Ok(());
            }
            Some((id, true)) => {
                info!(season = %key, %id, "taking over the collection vetrina created earlier");
                self.record(key, id, name)?;
                self.update(season, id, members).await;
                return Ok(());
            }
            None => {}
        }
        let ids: Vec<ItemId> = members.iter().copied().collect();
        match self.ctx.jellyfin().create_collection(name, &ids).await {
            Ok(id) => {
                let mut change = Change::new("create", name).detail(counted(key, ids.len()));
                if !id.is_placeholder() {
                    change = change.item(id.item_id());
                    self.record(key, id, name)?;
                }
                self.report.change(change);
                self.existing.push(Collection {
                    id,
                    name: name.to_owned(),
                    owned: true,
                });
            }
            Err(Error::Refused(Refusal::NameTaken { .. })) => self.refuse_name(key, name),
            Err(error) => self.report.error(format_args!(
                "season {key}: cannot create the collection \"{name}\": {}",
                describe(&error)
            )),
        }
        Ok(())
    }

    async fn update(&mut self, season: &Season, id: CollectionId, members: &BTreeSet<ItemId>) {
        let key = &season.key;
        let name = season.name.trim();
        let jellyfin: &'a Client = self.ctx.jellyfin();
        let current: BTreeSet<ItemId> = match jellyfin.collection_members(id).await {
            Ok(current) => current.into_iter().map(|member| member.id).collect(),
            Err(error) => {
                self.report.error(format_args!(
                    "season {key}: cannot read the collection \"{name}\": {}",
                    describe(&error)
                ));
                return;
            }
        };
        let add: Vec<ItemId> = members.difference(&current).copied().collect();
        let remove: Vec<ItemId> = current.difference(members).copied().collect();
        if !add.is_empty() {
            if let Err(error) = jellyfin.add_to_collection(id, &add).await {
                self.report.error(format_args!(
                    "season {key}: cannot add to the collection \"{name}\": {}",
                    describe(&error)
                ));
                return;
            }
            self.report.change(
                Change::new("add", name)
                    .item(id.item_id())
                    .detail(counted(key, add.len())),
            );
        }
        if !remove.is_empty() {
            if let Err(error) = jellyfin.remove_from_collection(id, &remove).await {
                self.report.error(format_args!(
                    "season {key}: cannot remove from the collection \"{name}\": {}",
                    describe(&error)
                ));
                return;
            }
            self.report.change(
                Change::new("remove", name)
                    .item(id.item_id())
                    .detail(counted(key, remove.len())),
            );
        }
    }

    async fn retire(
        &mut self,
        key: &SeasonKey,
        recorded: &Recorded,
        reason: &str,
    ) -> Result<bool, StateError> {
        match self.ctx.jellyfin().delete_collection(recorded.id).await {
            Ok(()) => {
                self.report.change(
                    Change::new("delete", &recorded.name)
                        .item(recorded.id.item_id())
                        .detail(format!("season {key}, {reason}")),
                );
                self.existing.retain(|c| c.id != recorded.id);
                self.forget(key)?;
                Ok(true)
            }
            Err(error) => {
                self.report.error(format_args!(
                    "season {key}: cannot delete the collection \"{}\": {}",
                    recorded.name,
                    describe(&error)
                ));
                Ok(false)
            }
        }
    }

    fn name_holder(
        &self,
        name: &str,
        except: Option<CollectionId>,
    ) -> Option<(CollectionId, bool)> {
        self.existing
            .iter()
            .find(|c| Some(c.id) != except && c.name.trim().eq_ignore_ascii_case(name))
            .map(|c| {
                let claimed = self.recorded.values().any(|r| r.id == c.id);
                (c.id, c.owned && !claimed)
            })
    }

    fn refuse_name(&mut self, key: &SeasonKey, name: &str) {
        let refusal = Refusal::NameTaken { name: name.into() };
        self.report.error(format_args!("season {key}: {refusal}"));
    }

    fn record(&mut self, key: &SeasonKey, id: CollectionId, name: &str) -> Result<(), StateError> {
        let name = name.to_owned();
        self.recorded.insert(key.clone(), Recorded { id, name });
        self.save()
    }

    fn forget(&mut self, key: &SeasonKey) -> Result<(), StateError> {
        self.recorded.remove(key);
        self.save()
    }

    fn save(&self) -> Result<(), StateError> {
        if self.ctx.dry_run() {
            Ok(())
        } else {
            self.ctx.state().save(COLLECTIONS_FILE, &self.recorded)
        }
    }
}

fn counted(key: &SeasonKey, count: usize) -> String {
    let noun = if count == 1 { "item" } else { "items" };
    format!("season {key}, {count} {noun}")
}

fn confidence<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f32, D::Error> {
    let value = f32::deserialize(deserializer)?;
    if (0.0..=1.0).contains(&value) {
        Ok(value)
    } else {
        Err(de::Error::custom(format!(
            "expected a confidence from 0 to 1, got {value}"
        )))
    }
}
