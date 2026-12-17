mod config;
mod pool;
mod store;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::anyhow;
use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use serde::Deserialize;
use tracing::{debug, info, warn};

use crate::jellyfin::{self, Image, ItemField, Query};
use crate::job::{Context, JobSpec};
use crate::model::{ImageType, ItemId, ItemKind, LibraryItem};
use crate::report::{Change, Report, describe};

pub use config::Config;
use pool::{Pool, Poster, Rules};
use store::{Entry, Pools, Rotation, Store};

const LOOKUP_BATCH: usize = 100;

pub fn jobs(config: &Config) -> Vec<JobSpec> {
    vec![
        JobSpec::new("posters", &config.schedule, rotate),
        JobSpec::manual("posters.restore", restore),
    ]
}

#[derive(Debug)]
struct Title {
    id: ItemId,
    label: String,
    tag: Option<String>,
    held: bool,
}

impl Title {
    fn new(item: LibraryItem, skip_tag: &str) -> Self {
        let tagged = !skip_tag.is_empty()
            && item
                .tags
                .iter()
                .any(|tag| tag.trim().eq_ignore_ascii_case(skip_tag));
        Self {
            id: item.id,
            label: item.label(),
            tag: item.image_tag(ImageType::Primary).map(str::to_owned),
            held: item.locked || tagged,
        }
    }
}

struct Calendar {
    today: Date,
    tz: TimeZone,
}

impl Calendar {
    fn days_since(&self, then: Timestamp) -> i64 {
        let day = then.to_zoned_datetime(self.tz.clone()).date();
        self.today.duration_since(day).as_hours() / 24
    }
}

async fn rotate(ctx: &Context) -> anyhow::Result<Report> {
    let config = &ctx.config().posters;
    let mut report = ctx.report();
    let store = Store::new(ctx.state(), !ctx.dry_run());
    let mut rotation = store.rotation()?;
    let rules = Rules {
        languages: &config.languages,
        min_width: config.min_width,
        size: usize::try_from(config.pool_size).unwrap_or(usize::MAX),
    };
    let fingerprint = rules.fingerprint();
    let mut pools = store.pools().unwrap_or_else(|error| {
        warn!(%error, "the poster pool cache is unreadable; rebuilding it");
        Pools::default()
    });
    let rebuilt = pools.rules != fingerprint;
    if rebuilt {
        pools = Pools {
            rules: fingerprint,
            items: BTreeMap::new(),
        };
    }
    let Some(titles) = scan(ctx, &config.skip_tag).await? else {
        return Ok(report);
    };
    let now = ctx.now().timestamp();
    let calendar = Calendar {
        today: ctx.now().date(),
        tz: ctx.timezone().clone(),
    };

    forget_missing(ctx, &store, &mut rotation, &titles, &mut report).await?;
    let (due, noticed) = plan(
        &titles,
        &mut rotation,
        &calendar,
        now,
        config.cooldown_days,
        &mut report,
    );
    if noticed {
        store.save_rotation(&rotation)?;
    }

    let budget = usize::try_from(config.max_per_run).unwrap_or(usize::MAX);
    debug!(
        titles = titles.len(),
        due = due.len(),
        "poster rotation planned"
    );
    let (mut attempts, mut lookups) = (0, 0);
    for index in due {
        if attempts >= budget || ctx.cancelled() {
            break;
        }
        let title = &titles[index];
        let stale = pools.items.get(&title.id).is_none_or(|pool| {
            calendar.days_since(pool.fetched) >= i64::from(config.pool_refresh_days)
        });
        if stale && lookups < budget {
            lookups += 1;
            match ctx
                .jellyfin()
                .remote_images(title.id, ImageType::Primary)
                .await
            {
                Ok(candidates) => {
                    pools
                        .items
                        .insert(title.id, Pool::build(candidates, rules, now));
                }
                Err(error) => {
                    report.error(format_args!(
                        "{}: cannot list remote posters: {}",
                        title.label,
                        describe(&error)
                    ));
                    continue;
                }
            }
        }
        let Some(pool) = pools.items.get(&title.id) else {
            continue;
        };
        let current = rotation
            .items
            .get(&title.id)
            .map(|entry| entry.url.as_str());
        let Some(poster) = pool.next(current) else {
            report.skip();
            continue;
        };
        attempts += 1;
        let tag = match apply(ctx, &store, title, poster).await {
            Ok(tag) => tag,
            Err(error) => {
                report.error(format_args!("{}: {error:#}", title.label));
                continue;
            }
        };
        report.change(
            Change::new("rotate", title.label.clone())
                .item(title.id)
                .detail(poster.describe()),
        );
        let entry = Entry {
            changed: now,
            tag,
            url: poster.url.clone(),
        };
        rotation.items.insert(title.id, entry);
        if let Err(error) = store.save_rotation(&rotation) {
            report.error(format_args!("cannot save the rotation state: {error}"));
            break;
        }
    }

    let cached = pools.items.len();
    let scanned: HashSet<ItemId> = titles.iter().map(|title| title.id).collect();
    pools.items.retain(|id, _| scanned.contains(id));
    if rebuilt || lookups > 0 || pools.items.len() != cached {
        store.save_pools(&pools)?;
    }
    Ok(report)
}

async fn scan(ctx: &Context, skip_tag: &str) -> Result<Option<Vec<Title>>, jellyfin::Error> {
    let mut scan = ctx
        .jellyfin()
        .scan(&[ItemKind::Movie, ItemKind::Series])
        .fields(&[ItemField::Tags, ItemField::Lock]);
    let mut seen = HashSet::new();
    let mut titles = Vec::new();
    while let Some(page) = scan.next_page().await? {
        if ctx.cancelled() {
            return Ok(None);
        }
        titles.extend(
            page.into_iter()
                .filter(|item| seen.insert(item.id))
                .map(|item| Title::new(item, skip_tag)),
        );
    }
    Ok(Some(titles))
}

fn plan(
    titles: &[Title],
    rotation: &mut Rotation,
    calendar: &Calendar,
    now: Timestamp,
    cooldown_days: u32,
    report: &mut Report,
) -> (Vec<usize>, bool) {
    let mut due: Vec<(Option<Timestamp>, u64, usize)> = Vec::new();
    let mut noticed = false;
    for (index, title) in titles.iter().enumerate() {
        let Some(tag) = title.tag.as_deref().filter(|_| !title.held) else {
            report.skip();
            continue;
        };
        match rotation.items.get_mut(&title.id) {
            None => due.push((None, spread(title.id), index)),
            Some(entry) if entry.tag.as_deref().is_some_and(|known| known != tag) => {
                entry.tag = Some(tag.to_owned());
                entry.changed = now;
                noticed = true;
                report.change(
                    Change::new("keep", title.label.clone())
                        .item(title.id)
                        .detail("changed outside vetrina, cooldown restarted"),
                );
            }
            Some(entry) => {
                if entry.tag.is_none() {
                    entry.tag = Some(tag.to_owned());
                    noticed = true;
                }
                if calendar.days_since(entry.changed) >= i64::from(cooldown_days) {
                    due.push((Some(entry.changed), spread(title.id), index));
                }
            }
        }
    }
    due.sort_unstable();
    (due.into_iter().map(|(.., index)| index).collect(), noticed)
}

fn spread(id: ItemId) -> u64 {
    id.to_string()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

async fn apply(
    ctx: &Context,
    store: &Store<'_>,
    title: &Title,
    poster: &Poster,
) -> anyhow::Result<Option<String>> {
    let jellyfin = ctx.jellyfin();
    if !ctx.dry_run() && !store.has_original(title.id)? {
        let original = jellyfin
            .image(title.id, ImageType::Primary)
            .await?
            .ok_or_else(|| anyhow!("the current poster is gone"))?;
        store.save_original(title.id, &restorable(original)?)?;
    }
    jellyfin
        .download_remote_image(title.id, ImageType::Primary, &poster.url)
        .await?;
    if ctx.dry_run() {
        return Ok(None);
    }
    match jellyfin.item(title.id).await {
        Ok(item) => Ok(item.and_then(|item| item.image_tags.get(&ImageType::Primary).cloned())),
        Err(error) => {
            warn!(item = %title.id, error = %describe(&error), "cannot read the new poster tag");
            Ok(None)
        }
    }
}

fn restorable(image: Image) -> anyhow::Result<Image> {
    if image.bytes.is_empty() || !image.content_type.starts_with("image/") {
        return Err(anyhow!(
            "the current poster ({}, {} bytes) could not be restored, so it is left alone",
            image.content_type,
            image.bytes.len()
        ));
    }
    Ok(image)
}

async fn forget_missing(
    ctx: &Context,
    store: &Store<'_>,
    rotation: &mut Rotation,
    titles: &[Title],
    report: &mut Report,
) -> anyhow::Result<()> {
    let mut tracked: Vec<ItemId> = rotation.items.keys().copied().collect();
    tracked.extend(store.original_ids()?);
    tracked.sort_unstable();
    tracked.dedup();
    let scanned: HashSet<ItemId> = titles.iter().map(|title| title.id).collect();
    let unseen: Vec<ItemId> = tracked
        .iter()
        .copied()
        .filter(|id| !scanned.contains(id))
        .collect();
    if unseen.is_empty() {
        return Ok(());
    }
    let existing = match existing(ctx, &unseen).await {
        Ok(existing) => existing,
        Err(error) => {
            report.error(format_args!(
                "cannot check which titles still exist: {}",
                describe(&error)
            ));
            return Ok(());
        }
    };
    let gone: Vec<ItemId> = unseen
        .into_iter()
        .filter(|id| !existing.contains(id))
        .collect();
    if gone.is_empty() {
        return Ok(());
    }
    if gone.len() == tracked.len() && tracked.len() > 1 {
        report.error(format_args!(
            "none of the {} titles vetrina changed exist on this server; keeping their saved originals in case this is the wrong server",
            tracked.len()
        ));
        return Ok(());
    }
    for id in &gone {
        rotation.items.remove(id);
    }
    store.save_rotation(rotation)?;
    for id in &gone {
        store.remove_original(*id)?;
        info!(item = %id, dry_run = ctx.dry_run(), "forgetting a title that is no longer on the server");
    }
    Ok(())
}

#[derive(Deserialize)]
struct Found {
    #[serde(rename = "Items", default)]
    items: Vec<FoundItem>,
}

#[derive(Deserialize)]
struct FoundItem {
    #[serde(rename = "Id")]
    id: ItemId,
}

async fn existing(ctx: &Context, ids: &[ItemId]) -> Result<HashSet<ItemId>, jellyfin::Error> {
    let mut found = HashSet::with_capacity(ids.len());
    for batch in ids.chunks(LOOKUP_BATCH) {
        let query = Query::new()
            .list("ids", batch)
            .with("enableTotalRecordCount", false)
            .with("enableUserData", false)
            .with("enableImages", false);
        let page: Found = ctx.jellyfin().get_json("/Items", query).await?;
        found.extend(page.items.into_iter().map(|item| item.id));
    }
    Ok(found)
}

async fn restore(ctx: &Context) -> anyhow::Result<Report> {
    let mut report = ctx.report();
    let store = Store::new(ctx.state(), !ctx.dry_run());
    let mut rotation = store.rotation()?;
    let ids = store.original_ids()?;
    let labels = labels(ctx, &ids).await;
    for &id in &ids {
        if ctx.cancelled() {
            break;
        }
        let label = labels.get(&id).cloned().unwrap_or_else(|| id.to_string());
        let image = match store.load_original(id) {
            Ok(Some(image)) => image,
            Ok(None) => continue,
            Err(error) => {
                report.error(format_args!("{label}: {error}"));
                continue;
            }
        };
        if let Err(error) = ctx
            .jellyfin()
            .upload_image(id, ImageType::Primary, &image)
            .await
        {
            report.error(format_args!("{label}: {}", describe(&error)));
            continue;
        }
        report.change(Change::new("restore", label).item(id).detail(format!(
            "{}, {} KiB",
            image.content_type,
            image.bytes.len().div_ceil(1024)
        )));
        rotation.items.remove(&id);
        if let Err(error) = store
            .save_rotation(&rotation)
            .and_then(|()| store.remove_original(id))
        {
            report.error(format_args!("cannot update the rotation state: {error}"));
            break;
        }
    }
    for id in rotation.items.keys() {
        if ids.binary_search(id).is_err() {
            report.error(format_args!(
                "{id}: vetrina changed this poster but has no saved original"
            ));
        }
    }
    Ok(report)
}

async fn labels(ctx: &Context, ids: &[ItemId]) -> HashMap<ItemId, String> {
    match ctx.jellyfin().library_items(ids).await {
        Ok(items) => items
            .into_iter()
            .map(|item| (item.id, item.label()))
            .collect(),
        Err(error) => {
            warn!(error = %describe(&error), "cannot look up title names");
            HashMap::new()
        }
    }
}
