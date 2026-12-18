mod collage;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Context as _;
use jiff::civil::Date;
use jiff::{Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::curator::shelves;
use crate::jellyfin::{Client, Image};
use crate::job::{Context, JobSpec};
use crate::model::{CollectionId, ImageType, ItemId, SeasonKey};
use crate::picture::Picture;
use crate::posters::store::{Content, fnv};
use crate::report::{Change, Report, describe};
use crate::schedule::Schedule;
use crate::seasons::{self, Recorded, Season};
use crate::state::StateError;

pub(crate) const STATE_FILE: &str = "covers/collections.json";

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub schedule: Schedule,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            schedule: Schedule::parse("15 5 * * *").expect("default covers schedule"),
        }
    }
}

pub fn jobs(config: &Config) -> Vec<JobSpec> {
    vec![JobSpec::new("covers", &config.schedule, run)]
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) overview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cover: Option<Cover>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending: Option<Cover>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kept: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Cover {
    pub(crate) tag: String,
    pub(crate) content: Content,
    pub(crate) week: String,
    pub(crate) members: Vec<Shown>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Shown {
    pub(crate) id: ItemId,
    pub(crate) tag: String,
}

pub(crate) struct Face<'a> {
    pub(crate) id: CollectionId,
    pub(crate) name: &'a str,
    pub(crate) text: Option<&'a str>,
}

async fn run(ctx: &Context) -> anyhow::Result<Report> {
    let mut report = ctx.report();
    let texts = texts(ctx)?;
    let client = ctx.jellyfin().unscoped();
    let owned: Vec<_> = client
        .collections()
        .await
        .context("cannot list the collections")?
        .into_iter()
        .filter(|collection| collection.owned)
        .collect();
    let mut dresser = Dresser::new(ctx, client)?;
    for collection in &owned {
        if ctx.cancelled() {
            break;
        }
        let face = Face {
            id: collection.id,
            name: &collection.name,
            text: texts.get(&collection.id).map(String::as_str),
        };
        if let Err(error) = dresser.dress(&face, &mut report).await {
            report.error(format_args!(
                "{}: {}",
                collection.name,
                describe(error.as_ref())
            ));
        }
    }
    if !ctx.cancelled() {
        let known: BTreeSet<CollectionId> = owned.iter().map(|collection| collection.id).collect();
        dresser.keep_only(&known);
    }
    dresser.save()?;
    Ok(report)
}

pub(crate) async fn dress_new(ctx: &Context, face: &Face<'_>, report: &mut Report) {
    if !ctx.config().covers.enabled || face.id.is_placeholder() {
        return;
    }
    let outcome = async {
        let mut dresser = Dresser::new(ctx, ctx.jellyfin().clone())?;
        let dressed = dresser.dress(face, report).await;
        dresser.save()?;
        dressed
    }
    .await;
    if let Err(error) = outcome {
        report.error(format_args!(
            "{}: the new collection is not dressed yet, the covers job tries again: {}",
            face.name,
            describe(error.as_ref())
        ));
    }
}

fn texts(ctx: &Context) -> Result<BTreeMap<CollectionId, String>, StateError> {
    let today = ctx.now().date();
    let mut texts = BTreeMap::new();
    let recorded: BTreeMap<SeasonKey, Recorded> = ctx.state().load(seasons::COLLECTIONS_FILE)?;
    for (key, recorded) in recorded {
        if let Some(season) = ctx.config().seasons.season.iter().find(|s| s.key == key) {
            texts.insert(recorded.id, season_text(season, today));
        }
    }
    let shelves: shelves::State = ctx.state().load(shelves::STATE_FILE)?;
    for shelf in shelves
        .current
        .iter()
        .chain(&shelves.incoming)
        .chain(&shelves.retired)
    {
        texts.insert(shelf.id, shelf.blurb.clone().unwrap_or_default());
    }
    Ok(texts)
}

pub(crate) fn season_text(season: &Season, today: Date) -> String {
    if let Some(text) = season
        .overview
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return text.to_owned();
    }
    let name = season.name.trim();
    match season.window.and_then(|window| window.occurrence(today)) {
        Some((start, end)) => format!(
            "{name} picks from your library, on from {} to {}.",
            start.strftime("%-d %B"),
            end.strftime("%-d %B")
        ),
        None => format!("{name} picks from your library."),
    }
}

pub(crate) fn description<'t>(
    current: &str,
    last: Option<&str>,
    wanted: &'t str,
    matched: bool,
) -> Option<&'t str> {
    let current = current.trim();
    if current == wanted {
        return None;
    }
    let ours = current.is_empty() || matched || last.is_some_and(|last| last.trim() == current);
    ours.then_some(wanted)
}

pub(crate) fn week(now: &ZonedDateTime) -> String {
    let iso = now.date().iso_week_date();
    format!("{}-W{:02}", iso.year(), iso.week())
}

pub(crate) fn choose(candidates: &[Shown], collection: CollectionId, week: &str) -> Vec<Shown> {
    let mut keyed: Vec<(u64, &Shown)> = candidates
        .iter()
        .map(|shown| {
            let key = format!("{week} {collection} {}", shown.id);
            (fnv(key.as_bytes()), shown)
        })
        .collect();
    keyed.sort_by_key(|&(key, shown)| (key, shown.id));
    keyed.dedup_by_key(|(_, shown)| shown.id);
    keyed
        .into_iter()
        .take(collage::CELLS)
        .map(|(_, shown)| shown.clone())
        .collect()
}

enum Next {
    Gone,
    Done,
    Make(Vec<Shown>),
}

struct Dresser<'a> {
    ctx: &'a Context,
    client: Client,
    entries: BTreeMap<CollectionId, Entry>,
    week: String,
    dirty: bool,
}

impl<'a> Dresser<'a> {
    fn new(ctx: &'a Context, client: Client) -> Result<Self, StateError> {
        Ok(Self {
            ctx,
            client,
            entries: ctx.state().load(STATE_FILE)?,
            week: week(ctx.now()),
            dirty: false,
        })
    }

    fn keep_only(&mut self, known: &BTreeSet<CollectionId>) {
        let before = self.entries.len();
        self.entries.retain(|id, _| known.contains(id));
        self.dirty |= self.entries.len() != before;
    }

    fn save(&self) -> Result<(), StateError> {
        if self.dirty && !self.ctx.dry_run() {
            self.ctx.state().save(STATE_FILE, &self.entries)
        } else {
            Ok(())
        }
    }

    async fn dress(&mut self, face: &Face<'_>, report: &mut Report) -> anyhow::Result<()> {
        let mut entry = self.entries.remove(&face.id).unwrap_or_default();
        let before = entry.clone();
        let next = self.prepare(face, &mut entry, report).await;
        if matches!(next, Ok(Next::Gone)) {
            self.dirty |= before != Entry::default();
            return Ok(());
        }
        self.dirty |= entry != before;
        self.entries.insert(face.id, entry);
        match next? {
            Next::Make(chosen) => self.make(face, chosen, report).await,
            Next::Gone | Next::Done => Ok(()),
        }
    }

    async fn prepare(
        &self,
        face: &Face<'_>,
        entry: &mut Entry,
        report: &mut Report,
    ) -> anyhow::Result<Next> {
        let Some(record) = self.client.record(face.id).await? else {
            return Ok(Next::Gone);
        };
        let item = face.id.item_id();
        let matched = record.provider_ids();
        let mut update = record.clone();
        let mut notes = Vec::new();
        if !record.locked() {
            update.lock();
            notes.push("locked".to_owned());
        }
        if !matched.is_empty() {
            update.clear_provider_ids();
            notes.push(format!("dropped the false match {}", matched.join(", ")));
        }
        let wanted = face.text.map(str::trim);
        let written = wanted.and_then(|wanted| {
            description(
                record.overview(),
                entry.overview.as_deref(),
                wanted,
                !matched.is_empty(),
            )
        });
        if let Some(text) = written {
            update.set_overview(text);
        }
        if update != record {
            self.client.update_collection(face.id, &update).await?;
            if !notes.is_empty() {
                report.change(
                    Change::new("lock", face.name)
                        .item(item)
                        .detail(notes.join(", ")),
                );
            }
            if let Some(text) = written {
                let detail = if text.is_empty() {
                    "cleared the description"
                } else {
                    text
                };
                report.change(Change::new("describe", face.name).item(item).detail(detail));
            }
        }
        if let Some(wanted) = wanted
            && (written.is_some() || record.overview().trim() == wanted)
        {
            entry.overview = Some(wanted.to_owned()).filter(|text| !text.is_empty());
        }
        if entry.kept.is_some() {
            report.skip();
            return Ok(Next::Done);
        }
        let mut current = record.image_tag(ImageType::Primary);
        if !matched.is_empty() {
            let foreign = record.images();
            for kind in &foreign {
                self.client.delete_collection_image(face.id, *kind).await?;
            }
            if !foreign.is_empty() {
                let kinds: BTreeSet<&str> = foreign.iter().map(|kind| kind.as_str()).collect();
                report.change(Change::new("clear", face.name).item(item).detail(format!(
                    "removed the {} images of the false match",
                    kinds.into_iter().collect::<Vec<_>>().join(", ")
                )));
            }
            entry.cover = None;
            entry.pending = None;
            current = None;
        }
        if let Some(tag) = current
            && entry.cover.as_ref().is_none_or(|cover| cover.tag != tag)
            && !self.recognise(face, tag, entry).await?
        {
            info!(collection = %face.id, name = face.name, "the cover was set by hand; vetrina leaves it alone from now on");
            entry.kept = Some(self.ctx.now().timestamp());
            report.skip();
            return Ok(Next::Done);
        }
        let candidates: Vec<Shown> = self
            .client
            .collection_posters(face.id)
            .await?
            .into_iter()
            .filter_map(|(id, tag)| Some(Shown { id, tag: tag? }))
            .collect();
        let chosen = choose(&candidates, face.id, &self.week);
        let fresh = current.is_some()
            && entry
                .cover
                .as_ref()
                .is_some_and(|cover| cover.week == self.week && cover.members == chosen);
        Ok(if chosen.is_empty() || fresh {
            Next::Done
        } else {
            Next::Make(chosen)
        })
    }

    async fn recognise(
        &self,
        face: &Face<'_>,
        tag: &str,
        entry: &mut Entry,
    ) -> anyhow::Result<bool> {
        if entry.cover.is_none() && entry.pending.is_none() {
            return Ok(false);
        }
        let Some(image) = self
            .client
            .image(face.id.item_id(), ImageType::Primary)
            .await?
        else {
            return Ok(false);
        };
        let content = Content::of(&image.bytes);
        if let Some(pending) = entry.pending.take_if(|pending| pending.content == content) {
            entry.cover = Some(Cover {
                tag: tag.to_owned(),
                ..pending
            });
            return Ok(true);
        }
        match entry.cover.as_mut() {
            Some(cover) if cover.content == content => {
                cover.tag = tag.to_owned();
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn make(
        &mut self,
        face: &Face<'_>,
        chosen: Vec<Shown>,
        report: &mut Report,
    ) -> anyhow::Result<()> {
        let item = face.id.item_id();
        let detail = format!(
            "{}, week {}",
            match chosen.len() {
                1 => "one poster".to_owned(),
                count => format!("collage of {count} posters"),
            },
            self.week
        );
        if self.ctx.dry_run() {
            report.change(Change::new("cover", face.name).item(item).detail(detail));
            return Ok(());
        }
        let Some(jpeg) = self.collage(&chosen).await? else {
            warn!(collection = %face.id, name = face.name, "none of the chosen posters could be read; the cover stays as it is");
            return Ok(());
        };
        let attempt = Cover {
            tag: String::new(),
            content: Content::of(&jpeg),
            week: self.week.clone(),
            members: chosen,
        };
        self.entries.entry(face.id).or_default().pending = Some(attempt.clone());
        self.dirty = true;
        self.save()?;
        let image = Image {
            content_type: "image/jpeg".into(),
            bytes: jpeg.into(),
        };
        self.client
            .set_collection_image(face.id, ImageType::Primary, &image)
            .await?;
        report.change(Change::new("cover", face.name).item(item).detail(detail));
        let tag = self
            .client
            .record(face.id)
            .await?
            .and_then(|record| record.image_tag(ImageType::Primary).map(str::to_owned));
        if let Some(tag) = tag {
            let entry = self.entries.entry(face.id).or_default();
            entry.pending = None;
            entry.cover = Some(Cover { tag, ..attempt });
        }
        Ok(())
    }

    async fn collage(&self, chosen: &[Shown]) -> anyhow::Result<Option<Vec<u8>>> {
        let (width, height) = collage::poster_size(chosen.len());
        let mut pictures = Vec::with_capacity(chosen.len());
        for shown in chosen {
            let Some(image) = self.client.poster(shown.id, width, height).await? else {
                warn!(item = %shown.id, "a chosen poster is missing; the cover goes without it");
                continue;
            };
            match Picture::decode_jpeg(&image.bytes) {
                Ok(picture) => pictures.push(picture),
                Err(error) => {
                    warn!(item = %shown.id, %error, "a chosen poster cannot be read; the cover goes without it");
                }
            }
        }
        collage::compose(&pictures)
            .map(|canvas| canvas.encode_jpeg(collage::QUALITY))
            .transpose()
            .map_err(Into::into)
    }
}
