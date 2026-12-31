pub(crate) mod amp;
mod config;
mod generate;
pub(crate) mod generated;
mod likeness;
pub(crate) mod plan;
pub(crate) mod pool;
pub(crate) mod print;
pub(crate) mod prints;
pub(crate) mod store;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context as _, anyhow};
use jiff::Timestamp;
use serde::Deserialize;
use tracing::{debug, info, warn};

use crate::jellyfin::{self, Client, Image, ItemField, Query};
use crate::job::{Context, JobSpec};
use crate::model::{ImageType, ItemId, ItemKind, LibraryItem};
use crate::report::{Change, Report, describe};
use crate::state::StateStore;

pub use config::Config;
use plan::{Calendar, Readiness, choose, on_display, plan};
use pool::{Pool, Poster, Ranking, Rules, Shown, Sorting};
use prints::{AT_ONCE, Prints};
use store::{Content, Entry, Pools, Rotation, Store};

const LOOKUP_BATCH: usize = 100;
const MISSING_DAYS: i64 = 30;
const TRIES: usize = 3;
const SAVE_EVERY: usize = 25;
pub(crate) const POOLS_JOB: &str = "posters.pools";
pub(crate) const NEXT_JOB: &str = "posters.next";
pub(crate) const BLACKLIST_JOB: &str = "posters.blacklist";

pub fn jobs(config: &Config) -> Vec<JobSpec> {
    vec![
        JobSpec::new("posters", &config.schedule, rotate),
        JobSpec::new("posters.added", &config.added_schedule, added),
        JobSpec::manual("posters.restore", restore),
        JobSpec::manual(POOLS_JOB, pools),
    ]
}

pub(crate) fn source_key(images: &[jellyfin::RemoteImage]) -> String {
    let joined = images
        .iter()
        .map(|image| image.url.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let content = Content::of(joined.as_bytes());
    format!("{}:{:016x}", content.size, content.fnv)
}

fn poster_key(url: &str) -> String {
    format!("{:016x}", store::fnv(url.as_bytes()))
}

#[derive(Debug)]
pub(crate) struct Title {
    pub(crate) id: ItemId,
    pub(crate) label: String,
    pub(crate) name: String,
    pub(crate) original_title: Option<String>,
    pub(crate) tag: Option<String>,
    pub(crate) blur: Option<String>,
    pub(crate) held: bool,
}

impl Title {
    pub(crate) fn new(item: LibraryItem, skip_tag: &str) -> Self {
        let tagged = !skip_tag.is_empty()
            && item
                .tags
                .iter()
                .any(|tag| tag.trim().eq_ignore_ascii_case(skip_tag));
        let label = item.label();
        let tag = item.image_tag(ImageType::Primary).map(str::to_owned);
        let blur = item.blur_hash(ImageType::Primary).map(str::to_owned);
        Self {
            id: item.id,
            label,
            name: item.name,
            original_title: item.original_title,
            tag,
            blur,
            held: item.locked || tagged,
        }
    }
}

pub(crate) const PRIORITY_FILE: &str = "posters/priority.json";
pub(crate) const SOURCES_FILE: &str = "posters/sources.json";
pub(crate) type Sources = BTreeMap<String, bool>;

pub(crate) fn effective(
    config: &Config,
    state: &StateStore,
) -> Result<Config, crate::state::StateError> {
    let mut resolved = config.clone();
    if let Some(priority) = state.load_opt(PRIORITY_FILE)? {
        resolved.provider_priority = priority;
    }
    match state.load::<Sources>(SOURCES_FILE) {
        Ok(sources) => {
            if let Some(&enabled) = sources.get(amp::KEY) {
                resolved.alternativemovieposters.enabled = enabled;
            }
        }
        Err(error) => {
            warn!(%error, "the dashboard's poster sources are unreadable; using the config file")
        }
    }
    Ok(resolved)
}

pub(crate) fn rules(config: &Config) -> Rules<'_> {
    Rules {
        languages: &config.languages,
        priority: &config.provider_priority,
        min_width: config.min_width,
        size: usize::try_from(config.pool_size).unwrap_or(usize::MAX),
        amp: config.alternativemovieposters.enabled,
    }
}

async fn rotate(ctx: &Context) -> anyhow::Result<Report> {
    let config = &effective(&ctx.config().posters, ctx.state())?;
    let mut report = ctx.report();
    let store = Store::new(ctx.state(), !ctx.dry_run());
    let mut rotation = store.rotation()?;
    let blacklist = store.blacklist()?;
    let mut generated = ctx.state().load::<generated::Artwork>(generated::FILE)?;
    let rules = rules(config);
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
    let Some(titles) = scan(ctx.jellyfin(), &config.skip_tag, || ctx.cancelled()).await? else {
        return Ok(report);
    };
    let mut prints = None;
    let amp = amp::Source::new(&config.alternativemovieposters);
    let now = ctx.now().timestamp();
    let calendar = Calendar::on(now, ctx.timezone());

    track_missing(
        ctx,
        &store,
        &mut rotation,
        &titles,
        &calendar,
        &mut generated,
        &mut report,
    )
    .await?;
    if recheck(ctx, &mut rotation, &titles, now, &mut report).await {
        store.save_rotation(&rotation)?;
    }
    let planned = plan(&titles, &rotation, &calendar, config.cooldown_days);
    report.skip_many(planned.skipped);
    let due = planned.due;
    let candidate = due
        .iter()
        .map(|&index| &titles[index])
        .find(|title| !generated.contains_key(&title.id));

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
        let readiness = Readiness::of(
            pools.items.get(&title.id),
            &calendar,
            config.pool_refresh_days,
        );
        if readiness.needs_lookup() && lookups < budget {
            let mut unchanged = false;
            if readiness == Readiness::Refresh
                && let Some(existing) = pools.items.get(&title.id)
            {
                match ctx
                    .jellyfin()
                    .remote_images(title.id, ImageType::Primary)
                    .await
                {
                    Ok(remote)
                        if existing.source.as_deref() == Some(source_key(&remote).as_str()) =>
                    {
                        lookups += 1;
                        if let Some(pool) = pools.items.get_mut(&title.id) {
                            pool.fetched = now;
                        }
                        unchanged = true;
                        debug!(item = %title.id, "remote posters are unchanged; only the pool date was refreshed");
                    }
                    Ok(_) => {}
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
            if !unchanged {
                lookups += 1;
                let prints = prints.get_or_insert_with(|| Prints::open(&store));
                match build(
                    ctx.jellyfin(),
                    amp.as_ref(),
                    prints,
                    rules,
                    title,
                    now,
                    &mut report,
                )
                .await
                {
                    Ok(pool) => {
                        report.aside += pool.aside.len();
                        pools.items.insert(title.id, pool);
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
        }
        let Some(pool) = pools.items.get(&title.id) else {
            continue;
        };
        // Merge only for selection. Refreshes always replace just the remote cache.
        let merged = generated::merge(&generated, title.id, pool);
        let raw = merged.as_ref().unwrap_or(pool);
        let allowed = raw.without_blocked(blacklist.blocked(title.id));
        let pool = &allowed;
        let entry = rotation.items.get(&title.id);
        let current = entry.and_then(|entry| entry.url.clone());
        let on_screen = on_display(pool, entry, title.tag.as_deref());
        let Some(mut poster) = choose(pool, entry, title.tag.as_deref()) else {
            report.skip();
            continue;
        };
        let shown = match current.as_deref() {
            Some(url) => pool.find(url),
            None => pool.jellyfin_pick.and_then(|at| pool.posters.get(at)),
        };
        let mut seen: Vec<&str> = shown.map(|shown| shown.url.as_str()).into_iter().collect();
        let (mut stays, mut stopped) = (None, false);
        for tries in 1..=TRIES {
            // Validate local artwork before touching Jellyfin or advancing cooldown.
            // A damaged file should never block a usable remote alternative.
            let mut local = None;
            if poster.url.starts_with(generated::PREFIX) {
                match generated::read(ctx.state(), &generated, title.id, &poster.url) {
                    Ok(image) => local = Some(image),
                    Err(error) => {
                        report.error(format_args!(
                            "{}: skipped generated poster ({error}). Restore the file or withdraw it from the pool.",
                            title.label
                        ));
                        seen.push(&poster.url);
                        let Some(next) = pool.choose(Some(&poster.url), on_screen).filter(|next| {
                            !seen.contains(&next.url.as_str())
                                && !next.url.starts_with(generated::PREFIX)
                        }) else {
                            if tries == 1 {
                                report.skip();
                            }
                            break;
                        };
                        poster = next;
                    }
                }
            }
            if tries == 1 {
                attempts += 1;
            }
            let outcome = apply(
                ctx.jellyfin(),
                ctx.dry_run(),
                &store,
                &mut rotation,
                title,
                poster,
                local,
            )
            .await;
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
            let compared = on_screen.is_some() && poster.print.is_some();
            let alike = !compared
                && title
                    .blur
                    .as_deref()
                    .zip(blur.as_deref())
                    .is_some_and(|(before, after)| likeness::alike(before, after));
            if !alike || tries == TRIES || ctx.cancelled() {
                break;
            }
            seen.push(&poster.url);
            match pool.choose(Some(&poster.url), on_screen) {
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
                    .detail(poster.describe())
                    .swap(current.clone(), poster.url.clone())
                    .thumbs(
                        current
                            .as_deref()
                            .and(shown)
                            .and_then(|shown| shown.thumbnail.clone()),
                        poster.thumbnail.clone(),
                    ),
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
    if let Some(prints) = prints {
        prints.save(&store)?;
    }
    if let Some(title) = candidate
        && !ctx.cancelled()
        && !ctx.dry_run()
        && ctx.trigger == crate::journal::Trigger::Scheduled
    {
        match generate::create(ctx, title, &mut generated).await {
            Ok(true) => report.change(
                Change::new("generate", &title.label)
                    .item(title.id)
                    .detail("Added to the poster pool"),
            ),
            Ok(false) => {}
            Err(error) => report.error(format_args!(
                "{}: cannot generate poster: {error}",
                title.label
            )),
        }
    }
    Ok(report)
}

async fn added(ctx: &Context) -> anyhow::Result<Report> {
    let config = &effective(&ctx.config().posters, ctx.state())?;
    let mut report = ctx.report();
    let mut pooling = Pooling::open(ctx.jellyfin(), ctx.state(), config, !ctx.dry_run());
    let Some(titles) = scan(&pooling.client, &config.skip_tag, || ctx.cancelled()).await? else {
        return Ok(report);
    };
    let budget = usize::try_from(config.max_per_run).unwrap_or(usize::MAX);
    let mut built = 0usize;
    for title in &titles {
        if ctx.cancelled() || built >= budget {
            break;
        }
        if pooling.pools.items.contains_key(&title.id) || title.held || title.tag.is_none() {
            continue;
        }
        match pooling.rebuild(title, &mut report).await {
            Ok(_) => {
                built += 1;
                if built.is_multiple_of(SAVE_EVERY) {
                    pooling.store.save_pools(&pooling.pools)?;
                }
            }
            Err(error) => report.error(format_args!(
                "{}: cannot list remote posters: {}",
                title.label,
                describe(&error)
            )),
        }
    }
    if built > 0 {
        pooling.save()?;
    }
    Ok(report)
}

async fn build(
    client: &Client,
    amp: Option<&amp::Source>,
    prints: &mut Prints,
    rules: Rules<'_>,
    title: &Title,
    now: Timestamp,
    report: &mut Report,
) -> Result<Pool, jellyfin::Error> {
    let wanted = rules.size.saturating_mul(2);
    let (remote, extra) = tokio::join!(client.remote_images(title.id, ImageType::Primary), async {
        match amp {
            Some(source) => source.candidates(title, wanted).await,
            None => Ok(Vec::new()),
        }
    });
    let remote = remote?;
    let source = source_key(&remote);
    let mut candidates = remote;
    match extra {
        Ok(extra) => candidates.extend(extra),
        Err(error) => report.error(format_args!(
            "{}: cannot search AlternativeMoviePosters: {}",
            title.label,
            describe(&error)
        )),
    }
    let ranking = Ranking::of(candidates, rules);
    let mut sorting = Sorting::new(&ranking);
    let mut queue = ranking.posters.into_iter();
    loop {
        let batch: Vec<Poster> = queue
            .by_ref()
            .filter(|poster| sorting.wants(poster))
            .take(AT_ONCE)
            .collect();
        if batch.is_empty() {
            break;
        }
        let found = prints.of(&batch).await;
        for (poster, print) in batch.into_iter().zip(found) {
            sorting.offer(poster, print);
        }
    }
    let shown = match title.tag.clone() {
        Some(tag) => prints
            .on_display(client, title.id)
            .await
            .map(|print| Shown { tag, print }),
        None => None,
    };
    let mut pool = sorting.finish(now, shown);
    pool.source = Some(source);
    Ok(pool)
}

async fn scan(
    client: &Client,
    skip_tag: &str,
    cancelled: impl Fn() -> bool,
) -> Result<Option<Vec<Title>>, jellyfin::Error> {
    let mut scan = client
        .scan(&[ItemKind::Movie, ItemKind::Series])
        .fields(&[ItemField::Tags, ItemField::Lock]);
    let mut seen = HashSet::new();
    let mut titles = Vec::new();
    while let Some(page) = scan.next_page().await? {
        if cancelled() {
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
    jellyfin: &Client,
    dry_run: bool,
    store: &Store<'_>,
    rotation: &mut Rotation,
    title: &Title,
    poster: &Poster,
    local: Option<Image>,
) -> Result<Applied, Failure> {
    keep_original(jellyfin, store, title)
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
    match local {
        Some(image) => {
            jellyfin
                .upload_image(title.id, ImageType::Primary, &image)
                .await
        }
        None => {
            jellyfin
                .download_remote_image(title.id, ImageType::Primary, &poster.url)
                .await
        }
    }
    .map_err(|error| Failure {
        error: anyhow::Error::new(error).context("cannot set the new poster"),
        sent: true,
    })?;
    if dry_run {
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

async fn keep_original(client: &Client, store: &Store<'_>, title: &Title) -> anyhow::Result<()> {
    if store.has_original(title.id)? {
        return Ok(());
    }
    let original = client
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
    generated: &mut generated::Artwork,
    report: &mut Report,
) -> anyhow::Result<()> {
    let now = ctx.now().timestamp();
    let mut tracked: Vec<ItemId> = rotation.items.keys().copied().collect();
    tracked.extend(generated.keys().copied());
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
    let mut files = Vec::new();
    let before = generated.len();
    for id in &forget {
        if let Some(Some(print)) = generated.remove(id) {
            files.push(print.path(*id));
        }
    }
    if !ctx.dry_run() && generated.len() != before {
        ctx.state().save(generated::FILE, generated)?;
        for file in files {
            ctx.state().remove(&file)?;
        }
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

#[derive(Debug)]
pub(crate) enum NextError {
    NotFound,
    Invalid(String),
    Apply(String),
    Jellyfin(jellyfin::Error),
    State(crate::state::StateError),
}

impl From<jellyfin::Error> for NextError {
    fn from(error: jellyfin::Error) -> Self {
        Self::Jellyfin(error)
    }
}

impl From<crate::state::StateError> for NextError {
    fn from(error: crate::state::StateError) -> Self {
        Self::State(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NextChange {
    pub(crate) key: Option<String>,
    pub(crate) applied: bool,
}

pub(crate) struct NextRequest<'a> {
    pub(crate) id: ItemId,
    pub(crate) key: Option<&'a str>,
    pub(crate) apply: bool,
}

pub(crate) async fn choose_next(
    client: &Client,
    state: &StateStore,
    config: &Config,
    live: bool,
    request: NextRequest<'_>,
    report: &mut Report,
) -> Result<NextChange, NextError> {
    let NextRequest {
        id,
        key,
        apply: apply_now,
    } = request;
    let config = effective(config, state)?;
    let store = Store::new(state, live);
    let mut rotation = store.rotation()?;
    let blacklist = store.blacklist()?;
    let generated = state.load::<generated::Artwork>(generated::FILE)?;
    let item = client
        .library_item(id)
        .await?
        .filter(|item| matches!(item.kind, ItemKind::Movie | ItemKind::Series))
        .ok_or(NextError::NotFound)?;
    let title = Title::new(item, &config.skip_tag);
    let now = Timestamp::now();
    let Some(key) = key else {
        let had = rotation
            .items
            .get_mut(&id)
            .and_then(|entry| entry.next.take())
            .is_some();
        if had {
            store.save_rotation(&rotation)?;
            report.change(
                Change::new("next", &title.label)
                    .item(id)
                    .detail("Cleared the chosen next poster"),
            );
        }
        return Ok(NextChange {
            key: None,
            applied: false,
        });
    };
    if title.held {
        return Err(NextError::Invalid(
            "this title is locked or skipped by vetrina".into(),
        ));
    }
    if title.tag.is_none() {
        return Err(NextError::Invalid(
            "this title has no poster to rotate".into(),
        ));
    }
    if let Some(entry) = rotation.items.get(&id) {
        if entry.kept.is_some() {
            return Err(NextError::Invalid(
                "this poster was changed by hand and is no longer rotated".into(),
            ));
        }
        if entry.changed.is_some() && entry.tag.as_deref() != title.tag.as_deref() {
            return Err(NextError::Invalid(
                "this poster changed outside vetrina and is no longer rotated".into(),
            ));
        }
    }
    let rules = rules(&config);
    let pools = match store.pools() {
        Ok(pools) if pools.rules == rules.fingerprint() => pools,
        _ => {
            return Err(NextError::Invalid(
                "this title's poster pool is not ready; refresh it first".into(),
            ));
        }
    };
    let pool = pools.items.get(&id).ok_or_else(|| {
        NextError::Invalid("this title has no poster pool yet; refresh it first".into())
    })?;
    let merged = generated::merge(&generated, id, pool);
    let raw = merged.as_ref().unwrap_or(pool);
    let allowed = raw.without_blocked(blacklist.blocked(id));
    let pool = &allowed;
    let poster = pool
        .posters
        .iter()
        .find(|poster| poster_key(&poster.url).eq_ignore_ascii_case(key))
        .cloned()
        .ok_or_else(|| {
            NextError::Invalid("that poster is no longer in the pool; refresh this title".into())
        })?;
    let current = rotation
        .items
        .get(&id)
        .filter(|entry| entry.kept.is_none())
        .and_then(|entry| entry.url.clone());
    if current.as_deref() == Some(poster.url.as_str()) {
        return Err(NextError::Invalid(
            "that poster is already on display".into(),
        ));
    }
    let shown_thumb = current
        .as_deref()
        .and_then(|url| pool.find(url))
        .and_then(|poster| poster.thumbnail.clone());
    let entry = rotation.items.entry(id).or_default();
    entry.next = Some(poster.url.clone());
    store.save_rotation(&rotation)?;
    report.change(
        Change::new("next", &title.label)
            .item(id)
            .detail(poster.describe()),
    );
    if !apply_now {
        return Ok(NextChange {
            key: Some(poster_key(&poster.url)),
            applied: false,
        });
    }
    let local = if poster.url.starts_with(generated::PREFIX) {
        Some(
            generated::read(state, &generated, id, &poster.url).map_err(|error| {
                NextError::Invalid(format!("cannot read the generated poster: {error}"))
            })?,
        )
    } else {
        None
    };
    let outcome = apply(client, !live, &store, &mut rotation, &title, &poster, local).await;
    let entry = rotation.items.entry(id).or_default();
    match outcome {
        Ok(applied) => {
            entry.rotated(now, applied.tag, poster.url.clone(), applied.content);
            store.save_rotation(&rotation)?;
            report.change(
                Change::new("rotate", &title.label)
                    .item(id)
                    .detail(poster.describe())
                    .swap(current.clone(), poster.url.clone())
                    .thumbs(shown_thumb, poster.thumbnail.clone()),
            );
            Ok(NextChange {
                key: None,
                applied: true,
            })
        }
        Err(failure) => {
            report.error(format_args!("{}: {:#}", title.label, failure.error));
            entry.fail(now, failure.sent);
            store.save_rotation(&rotation)?;
            Err(NextError::Apply(format!("{:#}", failure.error)))
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Refreshed {
    pub(crate) pools: usize,
    pub(crate) posters: usize,
    pub(crate) aside: usize,
    pub(crate) errors: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rebuilt {
    pub(crate) was: usize,
    pub(crate) posters: usize,
    pub(crate) aside: usize,
}

struct Pooling<'a> {
    client: Client,
    store: Store<'a>,
    rules: Rules<'a>,
    pools: Pools,
    prints: Prints,
    amp: Option<amp::Source>,
    now: Timestamp,
}

impl<'a> Pooling<'a> {
    fn open(client: &Client, state: &'a StateStore, config: &'a Config, live: bool) -> Self {
        let store = Store::new(state, live);
        let rules = rules(config);
        let fingerprint = rules.fingerprint();
        let pools = store
            .pools()
            .inspect_err(
                |error| warn!(%error, "the poster pool cache is unreadable; rebuilding it"),
            )
            .unwrap_or_default();
        let pools = if pools.rules == fingerprint {
            pools
        } else {
            Pools {
                rules: fingerprint,
                items: BTreeMap::new(),
            }
        };
        Self {
            client: client.reading(),
            store,
            rules,
            pools,
            prints: Prints::open(&store),
            amp: amp::Source::new(&config.alternativemovieposters),
            now: Timestamp::now(),
        }
    }

    async fn rebuild(
        &mut self,
        title: &Title,
        report: &mut Report,
    ) -> Result<Rebuilt, jellyfin::Error> {
        let pool = build(
            &self.client,
            self.amp.as_ref(),
            &mut self.prints,
            self.rules,
            title,
            self.now,
            report,
        )
        .await?;
        let (posters, aside) = (pool.posters.len(), pool.aside.len());
        report.aside += aside;
        let was = self
            .pools
            .items
            .insert(title.id, pool)
            .map_or(0, |pool| pool.posters.len());
        let detail = if aside == 0 {
            format!("{posters} posters, {was} before")
        } else {
            format!("{posters} posters, {aside} look-alikes set aside, {was} before")
        };
        report.change(
            Change::new("pool", &title.label)
                .item(title.id)
                .detail(detail),
        );
        Ok(Rebuilt {
            was,
            posters,
            aside,
        })
    }

    fn save(self) -> Result<(), crate::state::StateError> {
        self.store.save_pools(&self.pools)?;
        self.prints.save(&self.store)
    }
}

pub(crate) async fn refresh_title(
    client: &Client,
    state: &StateStore,
    config: &Config,
    live: bool,
    id: ItemId,
    report: &mut Report,
) -> Result<Option<Rebuilt>, jellyfin::Error> {
    let config = &effective(config, state)?;
    let mut pooling = Pooling::open(client, state, config, live);
    let Some(item) = pooling
        .client
        .library_item(id)
        .await?
        .filter(|item| matches!(item.kind, ItemKind::Movie | ItemKind::Series))
    else {
        return Ok(None);
    };
    let rebuilt = pooling
        .rebuild(&Title::new(item, &config.skip_tag), report)
        .await?;
    pooling.save()?;
    Ok(Some(rebuilt))
}

pub(crate) async fn refresh_all(
    client: &Client,
    state: &StateStore,
    config: &Config,
    live: bool,
    report: &mut Report,
    mut step: impl FnMut(usize, usize, Option<&str>),
    cancelled: impl Fn() -> bool,
) -> Result<Refreshed, jellyfin::Error> {
    let config = &effective(config, state)?;
    let mut pooling = Pooling::open(client, state, config, live);
    let Some(titles) = scan(&pooling.client, &config.skip_tag, &cancelled).await? else {
        return Ok(Refreshed::default());
    };
    let mut refreshed = Refreshed::default();
    for (done, title) in titles.iter().enumerate() {
        if cancelled() {
            break;
        }
        step(done, titles.len(), Some(&title.label));
        match pooling.rebuild(title, report).await {
            Ok(rebuilt) => {
                refreshed.pools += 1;
                refreshed.posters += rebuilt.posters;
                refreshed.aside += rebuilt.aside;
            }
            Err(error) => report.error(format_args!(
                "{}: cannot list remote posters: {}",
                title.label,
                describe(&error)
            )),
        }
        if (done + 1) % SAVE_EVERY == 0 {
            pooling.store.save_pools(&pooling.pools)?;
        }
    }
    step(titles.len(), titles.len(), None);
    if !cancelled() {
        let scanned: HashSet<ItemId> = titles.iter().map(|title| title.id).collect();
        pooling.pools.items.retain(|id, _| scanned.contains(id));
    }
    pooling.save()?;
    refreshed.errors = report.errors.len();
    Ok(refreshed)
}

async fn pools(ctx: &Context) -> anyhow::Result<Report> {
    let mut report = ctx.report();
    refresh_all(
        ctx.jellyfin(),
        ctx.state(),
        &ctx.config().posters,
        !ctx.dry_run(),
        &mut report,
        |_, _, _| {},
        || ctx.cancelled(),
    )
    .await?;
    Ok(report)
}
