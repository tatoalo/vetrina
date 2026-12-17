mod config;
mod likeness;
mod pool;
mod store;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context as _, anyhow};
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
use store::{Content, Entry, Pools, Rotation, Store};

const LOOKUP_BATCH: usize = 100;
const MISSING_DAYS: i64 = 30;
const TRIES: usize = 3;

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
    blur: Option<String>,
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
            blur: item.blur_hash(ImageType::Primary).map(str::to_owned),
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

    track_missing(
        ctx,
        &store,
        &mut rotation,
        &titles,
        &calendar,
        now,
        &mut report,
    )
    .await?;
    if recheck(ctx, &mut rotation, &titles, now, &mut report).await {
        store.save_rotation(&rotation)?;
    }
    let due = plan(
        &titles,
        &rotation,
        &calendar,
        config.cooldown_days,
        &mut report,
    );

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
                    rotation.items.entry(title.id).or_default().fail(now, false);
                    if !saved(&store, &rotation, &mut report) {
                        break;
                    }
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
            .and_then(|entry| entry.url.clone());
        let Some(mut poster) = pool.next(current.as_deref()) else {
            report.skip();
            continue;
        };
        let shown = match current.as_deref() {
            Some(url) => pool.posters.iter().find(|shown| shown.url == url),
            None => pool.jellyfin_pick.and_then(|at| pool.posters.get(at)),
        };
        let mut seen: Vec<&str> = shown.map(|shown| shown.url.as_str()).into_iter().collect();
        attempts += 1;
        let (mut stays, mut stopped) = (None, false);
        for tries in 1..=TRIES {
            let outcome = apply(ctx, &store, &mut rotation, title, poster).await;
            let entry = rotation.items.entry(title.id).or_default();
            let blur = match outcome {
                Ok(applied) => {
                    entry.rotated(now, applied.tag, poster.url.clone(), applied.content);
                    stays = Some(poster);
                    applied.blur
                }
                Err(failure) => {
                    report.error(format_args!("{}: {:#}", title.label, failure.error));
                    entry.fail(now, failure.sent);
                    None
                }
            };
            if !saved(&store, &rotation, &mut report) {
                stopped = true;
                break;
            }
            let alike = title
                .blur
                .as_deref()
                .zip(blur.as_deref())
                .is_some_and(|(before, after)| likeness::alike(before, after));
            if !alike || tries == TRIES || ctx.cancelled() {
                break;
            }
            seen.push(&poster.url);
            match pool.next(Some(&poster.url)) {
                Some(next) if !seen.contains(&next.url.as_str()) => {
                    debug!(
                        item = %title.id,
                        title = %title.label,
                        poster = %poster.url,
                        "passing over a poster that looks like the one on display"
                    );
                    poster = next;
                }
                _ => break,
            }
        }
        if let Some(poster) = stays {
            report.change(
                Change::new("rotate", title.label.clone())
                    .item(title.id)
                    .detail(poster.describe()),
            );
        }
        if stopped {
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

async fn recheck(
    ctx: &Context,
    rotation: &mut Rotation,
    titles: &[Title],
    now: Timestamp,
    report: &mut Report,
) -> bool {
    let mut noticed = false;
    for title in titles.iter().filter(|title| !title.held) {
        if ctx.cancelled() {
            break;
        }
        let (Some(tag), Some(entry)) = (title.tag.as_deref(), rotation.items.get_mut(&title.id))
        else {
            continue;
        };
        if entry.kept.is_some()
            || entry.changed.is_none()
            || entry.tag.as_deref().is_some_and(|known| known == tag)
        {
            continue;
        }
        if entry.tag.is_none() {
            match ctx.jellyfin().image(title.id, ImageType::Primary).await {
                Ok(Some(image)) => {
                    entry.tag = Some(tag.to_owned());
                    entry.content = Some(Content::of(&image.bytes));
                    noticed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    report.error(format_args!(
                        "{}: cannot read back the poster vetrina set: {}",
                        title.label,
                        describe(&error)
                    ));
                }
            }
            continue;
        }
        let detail = match entry.content {
            None => {
                "the poster changed and vetrina has no record to compare it with, so it is no longer rotated"
            }
            Some(record) => match ctx.jellyfin().image(title.id, ImageType::Primary).await {
                Ok(Some(image)) if Content::of(&image.bytes) == record => {
                    debug!(item = %title.id, "the poster tag changed but the poster did not");
                    entry.tag = Some(tag.to_owned());
                    noticed = true;
                    continue;
                }
                Ok(Some(_)) => "changed outside vetrina, no longer rotated",
                Ok(None) => continue,
                Err(error) => {
                    report.error(format_args!(
                        "{}: cannot check whether the poster was changed by hand: {}",
                        title.label,
                        describe(&error)
                    ));
                    continue;
                }
            },
        };
        entry.kept = Some(now);
        noticed = true;
        report.change(
            Change::new("keep", title.label.clone())
                .item(title.id)
                .detail(detail),
        );
    }
    noticed
}

fn plan(
    titles: &[Title],
    rotation: &Rotation,
    calendar: &Calendar,
    cooldown_days: u32,
    report: &mut Report,
) -> Vec<usize> {
    let mut due: Vec<(Option<Timestamp>, u64, usize)> = Vec::new();
    for (index, title) in titles.iter().enumerate() {
        let Some(tag) = title.tag.as_deref().filter(|_| !title.held) else {
            report.skip();
            continue;
        };
        let Some(entry) = rotation.items.get(&title.id) else {
            due.push((None, spread(title.id), index));
            continue;
        };
        if entry.kept.is_some() || (entry.changed.is_some() && entry.tag.as_deref() != Some(tag)) {
            report.skip();
            continue;
        }
        let last = entry.last_try();
        if last.is_none_or(|last| calendar.days_since(last) >= i64::from(cooldown_days)) {
            due.push((last, spread(title.id), index));
        }
    }
    due.sort_unstable();
    due.into_iter().map(|(.., index)| index).collect()
}

fn spread(id: ItemId) -> u64 {
    store::fnv(id.to_string().as_bytes())
}

fn saved(store: &Store<'_>, rotation: &Rotation, report: &mut Report) -> bool {
    store
        .save_rotation(rotation)
        .map_err(|error| report.error(format_args!("cannot save the rotation state: {error}")))
        .is_ok()
}

struct Failure {
    error: anyhow::Error,
    sent: bool,
}

#[derive(Default)]
struct Applied {
    tag: Option<String>,
    content: Option<Content>,
    blur: Option<String>,
}

async fn apply(
    ctx: &Context,
    store: &Store<'_>,
    rotation: &mut Rotation,
    title: &Title,
    poster: &Poster,
) -> Result<Applied, Failure> {
    let jellyfin = ctx.jellyfin();
    keep_original(ctx, store, title)
        .await
        .map_err(|error| Failure { error, sent: false })?;
    let entry = rotation.items.entry(title.id).or_default();
    entry.content = None;
    if entry.tag.take().is_some() {
        store.save_rotation(rotation).map_err(|error| Failure {
            error: anyhow::Error::new(error).context("cannot save the rotation state"),
            sent: false,
        })?;
    }
    jellyfin
        .download_remote_image(title.id, ImageType::Primary, &poster.url)
        .await
        .map_err(|error| Failure {
            error: anyhow::Error::new(error).context("cannot set the new poster"),
            sent: true,
        })?;
    if ctx.dry_run() {
        return Ok(Applied::default());
    }
    let (tag, blur) = match jellyfin.item(title.id).await {
        Ok(item) => item.map_or((None, None), |item| {
            (
                item.image_tags.get(&ImageType::Primary).cloned(),
                item.blur_hash(ImageType::Primary).map(str::to_owned),
            )
        }),
        Err(error) => {
            warn!(item = %title.id, error = %describe(&error), "cannot read the new poster tag");
            (None, None)
        }
    };
    let content = match jellyfin.image(title.id, ImageType::Primary).await {
        Ok(image) => image.map(|image| Content::of(&image.bytes)),
        Err(error) => {
            warn!(item = %title.id, error = %describe(&error), "cannot read the new poster back");
            None
        }
    };
    Ok(Applied { tag, content, blur })
}

async fn keep_original(ctx: &Context, store: &Store<'_>, title: &Title) -> anyhow::Result<()> {
    if store.has_original(title.id)? {
        return Ok(());
    }
    let original = ctx
        .jellyfin()
        .image(title.id, ImageType::Primary)
        .await
        .context("cannot read the current poster, so it is left alone")?
        .ok_or_else(|| anyhow!("the current poster is not on the server, so it is left alone"))?;
    store
        .save_original(title.id, &restorable(original)?)
        .context("cannot save the current poster, so it is left alone")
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

async fn track_missing(
    ctx: &Context,
    store: &Store<'_>,
    rotation: &mut Rotation,
    titles: &[Title],
    calendar: &Calendar,
    now: Timestamp,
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
    let existing = if unseen.is_empty() {
        Some(HashSet::new())
    } else {
        existing(ctx, &unseen)
            .await
            .map_err(|error| {
                report.error(format_args!(
                    "cannot check which titles still exist: {}",
                    describe(&error)
                ));
            })
            .ok()
    };
    let mut noticed = false;
    let mut absent = 0;
    let mut forget = Vec::new();
    for id in &tracked {
        let present = match &existing {
            _ if scanned.contains(id) => true,
            Some(existing) => existing.contains(id),
            None => continue,
        };
        if present {
            if let Some(entry) = rotation.items.get_mut(id)
                && entry.missing.take().is_some()
            {
                noticed = true;
            }
            continue;
        }
        absent += 1;
        let entry = rotation.items.entry(*id).or_default();
        let since = *entry.missing.get_or_insert_with(|| {
            noticed = true;
            info!(item = %id, "a title vetrina tracks is not on the server; it is forgotten after {MISSING_DAYS} days");
            now
        });
        if calendar.days_since(since) >= MISSING_DAYS {
            forget.push(*id);
        }
    }
    if absent == tracked.len() && absent > 1 {
        report.error(format_args!(
            "none of the {absent} titles vetrina tracks exist on this server; keeping their saved originals in case this is the wrong server"
        ));
        forget.clear();
    }
    for id in &forget {
        rotation.items.remove(id);
    }
    if noticed || !forget.is_empty() {
        store.save_rotation(rotation)?;
    }
    for id in &forget {
        store.remove_original(*id)?;
        info!(item = %id, dry_run = ctx.dry_run(), "forgetting a title that has been missing from the server for {MISSING_DAYS} days");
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
    let mut rotation = store.rotation().unwrap_or_else(|error| {
        warn!(%error, "the rotation state is unreadable; restoring every saved original without checking for posters changed by hand");
        Rotation::default()
    });
    let ids = store.original_ids()?;
    let current: HashMap<ItemId, LibraryItem> = ctx
        .jellyfin()
        .library_items(&ids)
        .await
        .context("cannot look up the titles with a saved original")?
        .into_iter()
        .map(|item| (item.id, item))
        .collect();
    for &id in &ids {
        if ctx.cancelled() {
            break;
        }
        let Some(item) = current.get(&id) else {
            report.error(format_args!(
                "{id}: not found in the allowed libraries; its saved original is kept"
            ));
            continue;
        };
        let label = item.label();
        let tag = item.image_tag(ImageType::Primary);
        let untouched = match rotation.items.get(&id) {
            Some(Entry {
                changed: Some(_),
                tag: Some(known),
                content,
                ..
            }) if tag.is_some_and(|tag| tag != known) => match content {
                None => Err("the poster changed since vetrina set it and vetrina has no record to compare it with".to_owned()),
                Some(record) => match ctx.jellyfin().image(id, ImageType::Primary).await {
                    Ok(image) => Ok(image.is_none_or(|image| Content::of(&image.bytes) == *record)),
                    Err(error) => Err(format!(
                        "cannot check whether the poster was changed by hand: {}",
                        describe(&error)
                    )),
                },
            },
            _ => Ok(true),
        };
        let untouched = match untouched {
            Ok(untouched) => untouched,
            Err(reason) => {
                report.error(format_args!(
                    "{label}: {reason}, so it is left as it is and its saved original is kept"
                ));
                continue;
            }
        };
        if !untouched {
            report.change(
                Change::new("keep", label)
                    .item(id)
                    .detail("changed outside vetrina, left as it is"),
            );
        } else {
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
        }
        rotation.items.remove(&id);
        if let Err(error) = store
            .save_rotation(&rotation)
            .and_then(|()| store.remove_original(id))
        {
            report.error(format_args!("cannot update the rotation state: {error}"));
            return Ok(report);
        }
    }
    let tracked = rotation.items.len();
    rotation.items.retain(|id, entry| {
        ids.binary_search(id).is_ok() || (entry.changed.is_some() && entry.kept.is_none())
    });
    if rotation.items.len() != tracked {
        store.save_rotation(&rotation)?;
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
