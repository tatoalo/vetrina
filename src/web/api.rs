use std::collections::{BTreeMap, HashMap};

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use serde_json::{Value, json};

use super::data::{About, Catalogue, Face, Live, Snapshot, key_text};
use super::{Fault, Web, param};
use crate::jellyfin::ItemSummary;
use crate::journal::{Entry as Logged, Journal, Run};
use crate::model::{CollectionId, ItemId};
use crate::posters::Title;
use crate::posters::plan::{Calendar, Night, Outlook, Readiness, choose};
use crate::posters::pool::{Pool, Poster};
use crate::posters::store::{Entry, Rotation};
use crate::schedule::Schedule;
use crate::seasons::Window;

const RECENT: usize = 24;
const FORECAST_DAYS: i64 = 14;
const MAX_RUNS_AHEAD: usize = 64;
const PAGE: usize = 50;
const MAX_PAGE: usize = 500;
const STATES: [&str; 6] = [
    "never_changed",
    "changed",
    "held",
    "kept",
    "failed",
    "no_poster",
];
const PROVIDER_HOSTS: [(&str, &str); 5] = [
    ("movieposterdb.com", "MoviePosterDB"),
    ("tmdb.org", "TheMovieDb"),
    ("fanart.tv", "Fanart"),
    ("thetvdb.com", "TheTVDB"),
    ("alternativemovieposters.com", "AlternativeMoviePosters"),
];

struct View<'a> {
    web: &'a Web,
    snap: &'a Snapshot,
    live: &'a Live,
    tz: &'a TimeZone,
    now: ZonedDateTime,
}

impl View<'_> {
    fn at(&self, timestamp: Timestamp) -> String {
        stamp(timestamp, self.tz)
    }

    fn catalogue(&self) -> Option<&Catalogue> {
        self.live.catalogue()
    }

    fn jellyfin(&self) -> Value {
        match &self.live.outcome {
            Ok(catalogue) => {
                let server = catalogue.client.server();
                json!({
                    "reachable": true,
                    "server": server.server_name,
                    "version": server.version,
                })
            }
            Err(error) => json!({ "reachable": false, "error": self.web.http.redact_text(error) }),
        }
    }

    fn forecast(&self, rotation: &Rotation) -> Option<Vec<Night>> {
        let config = &self.web.config.posters;
        let catalogue = self.catalogue().filter(|_| config.enabled)?;
        let runs = runs_ahead(&config.schedule, &self.now);
        let outlook = Outlook {
            titles: &catalogue.titles,
            rotation,
            pools: self.snap.usable_pools(),
            tz: self.tz,
            cooldown_days: config.cooldown_days,
            refresh_days: config.pool_refresh_days,
            budget: usize::try_from(config.max_per_run).unwrap_or(usize::MAX),
        };
        Some(outlook.forecast(&runs))
    }

    fn members(&self, id: CollectionId) -> Option<&[ItemSummary]> {
        self.catalogue()?.members(id)
    }

    fn face(&self, id: CollectionId) -> Option<&Face> {
        self.catalogue()?.face(id)
    }

    fn roster(&self, id: CollectionId) -> Option<Value> {
        let catalogue = self.catalogue()?;
        let list = catalogue.members(id)?;
        Some(
            list.iter()
                .map(|member| {
                    json!({
                        "id": member.id,
                        "name": member.name,
                        "year": member.production_year,
                        "tag": catalogue.get(member.id).and_then(|(title, _)| title.tag.as_deref()),
                    })
                })
                .collect(),
        )
    }

    fn wall(
        &self,
        id: ItemId,
        known: Option<(&Title, &About)>,
        entry: Option<&Entry>,
        due: Option<Date>,
    ) -> Value {
        let (provider, language) = on_display(id, entry, self.snap.pools());
        json!({
            "id": id,
            "name": known.map(|(_, about)| &about.name),
            "year": known.and_then(|(_, about)| about.year),
            "kind": known.map(|(_, about)| about.kind.as_str()),
            "tag": known.and_then(|(title, _)| title.tag.as_deref()),
            "state": state_of(known.map(|(title, _)| title), entry),
            "changed": entry.and_then(|entry| entry.changed).map(|at| self.at(at)),
            "due": due.map(|day| day.to_string()),
            "provider": provider,
            "language": language,
        })
    }
}

fn view<'a>(web: &'a Web, snap: &'a Snapshot, live: &'a Live) -> View<'a> {
    View {
        web,
        snap,
        live,
        tz: web.config.timezone.tz(),
        now: web.config.timezone.now(),
    }
}

pub(super) async fn overview(web: &Web) -> Result<Value, Fault> {
    let snap = web.snapshot().await?;
    let live = web.live(&snap).await;
    let view = view(web, &snap, &live);
    let rotation = snap.rotation()?;
    let journal = snap.journal()?;
    let originals = snap.originals()?;
    let config = &web.config.posters;
    let catalogue = view.catalogue();

    let mut states: BTreeMap<&str, usize> = STATES.iter().map(|state| (*state, 0)).collect();
    let mut shown: Vec<(&str, &str)> = Vec::new();
    match catalogue {
        Some(catalogue) => {
            for title in &catalogue.titles {
                let entry = rotation.items.get(&title.id);
                *states.entry(state_of(Some(title), entry)).or_default() += 1;
                shown.push(on_display(title.id, entry, snap.pools()));
            }
        }
        None => {
            for (id, entry) in &rotation.items {
                *states.entry(state_of(None, Some(entry))).or_default() += 1;
                shown.push(on_display(*id, Some(entry), snap.pools()));
            }
        }
    }
    let in_pools = snap
        .pools()
        .values()
        .flat_map(|pool| &pool.posters)
        .map(|poster| (poster.provider.as_str(), poster.language.as_str()));

    let mut recent: Vec<(ItemId, &Entry, Timestamp)> = rotation
        .items
        .iter()
        .filter_map(|(id, entry)| Some((*id, entry, entry.changed?)))
        .collect();
    recent.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    recent.truncate(RECENT);
    let recent: Vec<Value> = recent
        .into_iter()
        .map(|(id, entry, at)| {
            let known = catalogue.and_then(|catalogue| catalogue.get(id));
            let pool = snap.pools().get(&id);
            json!({
                "id": id,
                "name": known.map(|(_, about)| &about.name),
                "year": known.and_then(|(_, about)| about.year),
                "tag": known.and_then(|(title, _)| title.tag.as_deref()),
                "at": view.at(at),
                "state": state_of(known.map(|(title, _)| title), Some(entry)),
                "poster": entry.url.as_deref().map(|url| past(url, pool)),
                "replaced": entry.url.as_deref().and_then(|url| replaced_by(journal, id, url, pool)),
            })
        })
        .collect();

    let nights = view.forecast(rotation);
    let due = nights.as_ref().and_then(|nights| {
        let night = nights.first()?;
        let catalogue = catalogue?;
        let titles: Vec<Value> = night
            .picks
            .iter()
            .filter_map(|&(index, ready)| {
                let title = catalogue.titles.get(index)?;
                let about = catalogue.about.get(index)?;
                let entry = rotation.items.get(&title.id);
                let pool = snap.usable_pools().get(&title.id);
                let next = pool
                    .filter(|_| ready == Readiness::Ready)
                    .and_then(|pool| choose(pool, entry, title.tag.as_deref()));
                Some(json!({
                    "id": title.id,
                    "name": about.name,
                    "year": about.year,
                    "kind": about.kind.as_str(),
                    "tag": title.tag,
                    "state": state_of(Some(title), entry),
                    "pool": readiness(ready),
                    "next_try": next.map(pooled),
                }))
            })
            .collect();
        Some(json!({ "run": view.at(night.at), "titles": titles }))
    });
    let forecast = nights.as_ref().map(|nights| {
        nights
            .iter()
            .map(|night| {
                json!({
                    "run": view.at(night.at),
                    "date": night.at.to_zoned_datetime(view.tz.clone()).date().to_string(),
                    "changes": night.changes,
                    "waiting": night.waiting,
                })
            })
            .collect::<Vec<Value>>()
    });

    let jobs: Vec<Value> = web
        .jobs
        .iter()
        .map(|job| {
            let next = job
                .schedule
                .as_ref()
                .filter(|_| job.enabled)
                .and_then(|schedule| schedule.next_after(&view.now))
                .map(|next| view.at(next.timestamp()));
            let last = journal.runs.iter().rev().find(|run| run.job == job.name);
            json!({
                "name": job.name,
                "module": job.module,
                "enabled": job.enabled,
                "schedule": job.schedule.as_ref().map(Schedule::as_str),
                "next_run": next,
                "last_run": last.map(|run| run_json(run, &snap, web, false)),
            })
        })
        .collect();

    Ok(json!({
        "generation": super::studio::settings(web)?,
        "sources": config.enabled.then(|| sources(snap.amp, config.alternativemovieposters.enabled)),
        "version": crate::VERSION,
        "now": view.at(view.now.timestamp()),
        "timezone": web.config.timezone.name(),
        "dry_run": web.dry_run,
        "actions": web.actions,
        "curator": web.config.curator.enabled && (web.config.curator.classify_enabled || web.config.curator.shelves_enabled),
        "classify": web.config.curator.enabled && web.config.curator.classify_enabled,
        "shelves": web.config.curator.enabled && web.config.curator.shelves_enabled,
        "jellyfin": view.jellyfin(),
        "heartbeat_secs": crate::state::heartbeat_age(web.state.dir()).ok().map(|age| age.as_secs()),
        "jobs": jobs,
        "posters": {
            "enabled": config.enabled,
            "titles": catalogue.map(|catalogue| catalogue.titles.len()),
            "never_changed": states.get("never_changed"),
            "changed": states.get("changed"),
            "held": states.get("held"),
            "kept": states.get("kept"),
            "failed": states.get("failed"),
            "no_poster": states.get("no_poster"),
            "originals": {
                "count": originals.len(),
                "bytes": originals.values().fold(0u64, |total, size| total.saturating_add(*size)),
            },
            "cooldown_days": config.cooldown_days,
            "changed_today": rotation.items.values().filter(|entry|entry.changed.is_some_and(|at|at.to_zoned_datetime(view.tz.clone()).date()==view.now.date())).count(),
            "max_per_run": config.max_per_run,
            "pool_size": config.pool_size,
            "languages": config.languages,
            "provider_priority": snap.priority,
            "provider_defaults": config.provider_priority,
            "providers": snap.providers(config),
            "pools_current": snap.pools_current(),
        },
        "mix": {
            "on_display": mix(shown.into_iter()),
            "pools": mix(in_pools),
            "aside": snap.pools().values().map(|pool| pool.aside.len()).sum::<usize>(),
        },
        "recent": recent,
        "due": due,
        "forecast": forecast,
    }))
}

pub(super) fn sources(enabled: bool, configured: bool) -> Value {
    json!({ (crate::posters::amp::KEY): { "enabled": enabled, "configured": configured } })
}

pub(super) async fn seasons(web: &Web) -> Result<Value, Fault> {
    let snap = web.snapshot().await?;
    let live = web.live(&snap).await;
    let view = view(web, &snap, &live);
    let collections = snap.collections()?;
    let verdicts = snap.verdicts()?;
    let config = &web.config.seasons;
    let today = view.now.date();
    let seasons: Vec<Value> = config
        .season
        .iter()
        .map(|season| {
            let active = config.enabled && season.is_active(today);
            let timing = season
                .window
                .and_then(|window| window.occurrence(today))
                .map(|(from, until)| {
                    let length = days(from, until) + 1;
                    if season.is_active(today) {
                        json!({ "from": from.to_string(), "until": until.to_string(), "days": length, "day": days(from, today) + 1 })
                    } else {
                        json!({ "from": from.to_string(), "until": until.to_string(), "days": length, "opens_in": days(today, from) })
                    }
                });
            let collection = collections.get(&season.key).map(|recorded| {
                json!({
                    "id": recorded.id,
                    "name": recorded.name,
                    "overview": view.face(recorded.id).and_then(|face| face.overview.as_deref()),
                    "tag": view.face(recorded.id).and_then(|face| face.tag.as_deref()),
                    "members": view.roster(recorded.id),
                })
            });
            json!({
                "key": season.key.as_str(),
                "name": season.name,
                "window": season.window.map(|window| window.to_string()),
                "active": active,
                "occurrence": timing,
                "spans": season.window.map(|window| spans(window, today.year())).unwrap_or_default(),
                "collection": collection,
                "classified": verdicts.map(|verdicts| verdicts.confident(&season.key, config.min_confidence).count()),
            })
        })
        .collect();
    Ok(json!({
        "enabled": config.enabled,
        "today": today.to_string(),
        "min_confidence": rounded(config.min_confidence),
        "min_items": config.min_items.get(),
        "jellyfin": view.jellyfin(),
        "seasons": seasons,
    }))
}

pub(super) async fn curator(web: &Web, query: &str) -> Result<Value, Fault> {
    let snap = web.snapshot().await?;
    let live = web.live(&snap).await;
    let view = view(web, &snap, &live);
    let shelves = snap.shelves()?;
    let verdicts = snap.verdicts()?;
    let config = &web.config.curator;
    let current: Vec<Value> = shelves
        .current
        .iter()
        .map(|shelf| {
            json!({
                "id": shelf.id,
                "model": shelf.model,
                "name": shelf.name,
                "created_at": view.at(shelf.created_at),
                "overview": view.face(shelf.id).and_then(|face| face.overview.as_deref()).or(shelf.blurb.as_deref()),
                "tag": view.face(shelf.id).and_then(|face| face.tag.as_deref()),
                "members": view.roster(shelf.id),
            })
        })
        .collect();
    let past: Vec<&String> = shelves
        .history
        .iter()
        .filter(|name| !shelves.current.iter().any(|shelf| &shelf.name == *name))
        .collect();
    let classification = verdicts.map(|verdicts| {
        let count = |key: &str| {
            verdicts
                .meta
                .get(key)
                .and_then(|value| value.parse::<u64>().ok())
        };
        let titles = count("titles");
        let pending = count("pending");
        json!({
            "model": verdicts.model,
            "generated_at": view.at(verdicts.generated_at),
            "titles": titles,
            "classified": titles.zip(pending).map(|(titles, pending)| titles.saturating_sub(pending)),
            "pending": pending,
        })
    });
    Ok(json!({
        "enabled": config.enabled,
        "model": config.model,
        "classify_enabled": config.classify_enabled,
        "shelves_enabled": config.shelves_enabled,
        "shelf_count": config.shelf_count,
        "classification": classification,
        "shelves": current,
        "past": past,
        "history": decisions(&view, snap.journal()?, query, None),
        "threshold": rounded(web.config.seasons.min_confidence),
        "jellyfin": view.jellyfin(),
    }))
}

pub(super) async fn activity(web: &Web, query: &str) -> Result<Value, Fault> {
    let snap = web.snapshot().await?;
    let journal = snap.journal()?;
    let number = |name| param(query, name).and_then(|value| value.parse::<usize>().ok());
    let offset = number("offset").unwrap_or(0);
    let limit = number("limit").unwrap_or(PAGE).clamp(1, MAX_PAGE);
    let job = param(query, "job");
    let failed_only = param(query, "errors") == Some("1");
    let matching: Vec<&Run> = journal
        .runs
        .iter()
        .rev()
        .filter(|run| job.is_none_or(|job| run.job == job))
        .filter(|run| !failed_only || !run.errors.is_empty())
        .collect();
    let runs: Vec<Value> = matching
        .iter()
        .skip(offset)
        .take(limit)
        .map(|run| run_json(run, &snap, web, true))
        .collect();
    Ok(json!({
        "total": matching.len(),
        "offset": offset,
        "limit": limit,
        "runs": runs,
    }))
}

pub(super) async fn titles(web: &Web) -> Result<Value, Fault> {
    let snap = web.snapshot().await?;
    let live = web.live(&snap).await;
    let view = view(web, &snap, &live);
    let rotation = snap.rotation()?;
    let due = due_days(&view, rotation);
    let titles: Vec<Value> = match view.catalogue() {
        Some(catalogue) => catalogue
            .titles
            .iter()
            .zip(&catalogue.about)
            .map(|(title, about)| {
                view.wall(
                    title.id,
                    Some((title, about)),
                    rotation.items.get(&title.id),
                    due.get(&title.id).copied(),
                )
            })
            .collect(),
        None => {
            let originals = snap.originals()?;
            let mut ids: Vec<ItemId> = rotation.items.keys().copied().collect();
            ids.extend(originals.keys().copied());
            ids.sort_unstable();
            ids.dedup();
            ids.into_iter()
                .map(|id| view.wall(id, None, rotation.items.get(&id), None))
                .collect()
        }
    };
    Ok(json!({ "jellyfin": view.jellyfin(), "titles": titles }))
}

pub(super) async fn title(web: &Web, id: ItemId) -> Result<Value, Fault> {
    let snap = web.snapshot().await?;
    let live = web.live(&snap).await;
    let view = view(web, &snap, &live);
    let rotation = snap.rotation()?;
    let journal = snap.journal()?;
    let originals = snap.originals()?;
    let verdicts = snap.verdicts()?;
    let collections = snap.collections()?;
    let shelves = snap.shelves()?;
    let known = view.catalogue().and_then(|catalogue| catalogue.get(id));
    let entry = rotation.items.get(&id);
    let saved = originals.get(&id);
    if known.is_none() && entry.is_none() && saved.is_none() {
        return Err(Fault::NotFound);
    }
    let due = due_days(&view, rotation).get(&id).copied();
    let mut value = view.wall(id, known, entry, due);
    let rotates = matches!(
        state_of(known.map(|(title, _)| title), entry),
        "never_changed" | "changed" | "failed"
    );

    let config = &web.config.posters;
    let calendar = Calendar::on(view.now.timestamp(), view.tz);
    let current = entry
        .filter(|entry| entry.kept.is_none())
        .and_then(|entry| entry.url.as_deref());
    let pool_ref = snap.pools().get(&id);
    let pool = pool_ref.map(|pool| {
        let usable = snap.usable_pools().contains_key(&id)
            && Readiness::of(Some(pool), &calendar, config.pool_refresh_days) == Readiness::Ready;
        let tag = known.and_then(|(title, _)| title.tag.as_deref());
        let next = choose(pool, entry, tag).filter(|_| usable && rotates);
        let local = snap
            .artwork
            .as_ref()
            .ok()
            .and_then(|art| art.get(&id))
            .and_then(Option::as_ref);
        let pinned = entry.and_then(|entry| entry.next.as_deref());
        let posters: Vec<Value> = pool
            .posters
            .iter()
            .enumerate()
            .map(|(at, poster)| {
                let mut shown = pooled(poster);
                if let Some(print) = local.filter(|print| poster.url == print.url(id)) {
                    shown["generated"] = json!({
                        "model": print.model, "created": view.at(print.created),
                        "withdraw": (web.actions && !web.dry_run).then_some(&print.key)
                    });
                }
                let on_display = current == Some(poster.url.as_str());
                let is_pinned = pinned == Some(poster.url.as_str());
                shown["on_display"] = on_display.into();
                shown["next_try"] = next.is_some_and(|next| next.url == poster.url).into();
                shown["jellyfin_pick"] = (pool.jellyfin_pick == Some(at)).into();
                shown["pinned"] = is_pinned.into();
                shown["pick"] = (web.actions && !web.dry_run && rotates && !on_display).into();
                shown["clear"] = (web.actions && !web.dry_run && is_pinned).into();
                shown["blacklist"] = (web.actions && !web.dry_run).into();
                shown
            })
            .collect();
        let aside: Vec<Value> = pool
            .aside
            .iter()
            .map(|aside| {
                let mut shown = pooled(&aside.poster);
                shown["on_display"] = (current == Some(aside.poster.url.as_str())).into();
                shown["alike"] = key_text(&aside.alike).into();
                shown["distance"] = rounded(aside.distance).into();
                shown
            })
            .collect();
        let blacklisted: Vec<Value> = snap
            .blacklisted(id)
            .iter()
            .map(|poster| {
                let mut shown = pooled(poster);
                shown["on_display"] = (current == Some(poster.url.as_str())).into();
                shown["restore"] = (web.actions && !web.dry_run).into();
                shown
            })
            .collect();
        json!({
            "fetched": (pool.fetched != Timestamp::UNIX_EPOCH).then(|| view.at(pool.fetched)),
            "usable": usable,
            "posters": posters,
            "aside": aside,
            "blacklisted": blacklisted,
        })
    });

    let history: Vec<Value> = journal
        .runs
        .iter()
        .rev()
        .flat_map(|run| {
            run.changes
                .iter()
                .filter(move |change| change.item == Some(id))
                .map(move |change| (run, change))
        })
        .map(|(run, change)| {
            let swap = change.swap.as_ref();
            json!({
                "at": view.at(run.started),
                "job": run.job,
                "dry_run": run.dry_run,
                "trigger": run.trigger,
                "action": change.action,
                "detail": change.detail,
                "poster": swap.map(|swap| past(&swap.to, pool_ref)),
                "replaced": swap.map(|swap| replaced(swap.from.as_deref(), pool_ref)),
            })
        })
        .collect();

    let seasons: Vec<Value> = web
        .config
        .seasons
        .season
        .iter()
        .filter_map(|season| {
            let confidence = verdicts.and_then(|verdicts| {
                verdicts
                    .season(&season.key)
                    .iter()
                    .find(|verdict| verdict.item == id)
                    .map(|verdict| verdict.confidence)
            });
            let member = collections
                .get(&season.key)
                .and_then(|recorded| view.members(recorded.id))
                .map(|members| members.iter().any(|member| member.id == id));
            (confidence.is_some() || member == Some(true)).then(|| {
                json!({
                    "key": season.key.as_str(),
                    "name": season.name,
                    "confidence": confidence.map(rounded),
                    "member": member,
                    "active": web.config.seasons.enabled && season.is_active(view.now.date()),
                })
            })
        })
        .collect();
    let on_shelves: Vec<Value> = shelves
        .current
        .iter()
        .filter(|shelf| {
            view.members(shelf.id)
                .is_some_and(|members| members.iter().any(|member| member.id == id))
        })
        .map(|shelf| json!({ "id": shelf.id, "name": shelf.name }))
        .collect();

    if let Some(fields) = value.as_object_mut() {
        fields.insert("pool".into(), pool.into());
        fields.insert(
            "original".into(),
            json!({ "saved": saved.is_some(), "bytes": saved }),
        );
        fields.insert("history".into(), history.into());
        if web.config.curator.enabled && web.config.curator.classify_enabled {
            fields.insert("decisions".into(), decisions(&view, journal, "", Some(id)));
        }
        fields.insert("seasons".into(), seasons.into());
        fields.insert("shelves".into(), on_shelves.into());
        fields.insert("jellyfin".into(), view.jellyfin());
    }
    Ok(value)
}

fn run_json(run: &Run, snap: &Snapshot, web: &Web, full: bool) -> Value {
    let mut value = json!({
        "job": run.job,
        "started": stamp(run.started, web.config.timezone.tz()),
        "duration_secs": run.millis as f64 / 1000.0,
        "dry_run": run.dry_run,
        "trigger": run.trigger,
        "changed": run.changed,
        "skipped": run.skipped,
        "aside": run.aside,
        "errors": run.errors.len().saturating_add(run.errors_cut),
    });
    if full && let Some(fields) = value.as_object_mut() {
        let changes: Vec<Value> = run
            .changes
            .iter()
            .map(|change| change_json(change, snap))
            .collect();
        fields.insert("changes".into(), changes.into());
        if let Some(review) = &run.history.review {
            fields.insert("evaluated".into(), review.evaluated.into());
            fields.insert("pending".into(), review.pending.into());
        }
        fields.insert("cut".into(), run.cut.into());
        fields.insert("history_cut".into(), run.history.cut.into());
        let errors: Vec<String> = run
            .errors
            .iter()
            .map(|error| web.http.redact_text(error))
            .collect();
        fields.insert("errors".into(), errors.into());
        fields.insert("errors_cut".into(), run.errors_cut.into());
    }
    value
}

fn change_json(change: &Logged, snap: &Snapshot) -> Value {
    let swap = change.swap.as_ref();
    let pool = change.item.and_then(|id| snap.pools().get(&id));
    let season = change.item.and_then(|id| {
        snap.collections()
            .ok()?
            .iter()
            .find(|(_, s)| s.id.item_id() == id)
            .map(|(key, _)| key)
    });
    let shelf = change.item.and_then(|id| {
        snap.shelves()
            .ok()?
            .current
            .iter()
            .find(|s| s.id.item_id() == id)
            .map(|s| s.id)
    });
    json!({
        "action": change.action,
        "subject": change.subject,
        "season":season,
        "shelf":shelf,
        "item": change.item,
        "detail": change.detail,
        "poster": swap.map(|swap| past(&swap.to, pool)),
        "replaced": swap.map(|swap| replaced(swap.from.as_deref(), pool)),
    })
}

fn due_days(view: &View<'_>, rotation: &Rotation) -> HashMap<ItemId, Date> {
    let mut due = HashMap::new();
    let (Some(nights), Some(catalogue)) = (view.forecast(rotation), view.catalogue()) else {
        return due;
    };
    for night in &nights {
        let day = night.at.to_zoned_datetime(view.tz.clone()).date();
        for &(index, ready) in &night.picks {
            if ready != Readiness::Single
                && let Some(title) = catalogue.titles.get(index)
            {
                due.entry(title.id).or_insert(day);
            }
        }
    }
    due
}

fn runs_ahead(schedule: &Schedule, now: &ZonedDateTime) -> Vec<Timestamp> {
    let mut runs = Vec::new();
    let Ok(end) = now
        .timestamp()
        .checked_add(SignedDuration::from_hours(24 * FORECAST_DAYS))
    else {
        return runs;
    };
    let mut after = now.clone();
    while runs.len() < MAX_RUNS_AHEAD {
        let Some(next) = schedule.next_after(&after) else {
            break;
        };
        if next.timestamp() > end {
            break;
        }
        runs.push(next.timestamp());
        after = next;
    }
    runs
}

pub(super) fn stamp(timestamp: Timestamp, tz: &TimeZone) -> String {
    timestamp
        .to_zoned_datetime(tz.clone())
        .strftime("%Y-%m-%dT%H:%M:%S%:z")
        .to_string()
}

fn days(from: Date, to: Date) -> i64 {
    to.duration_since(from).as_hours() / 24
}

fn spans(window: Window, year: i16) -> Vec<Value> {
    let (Ok(first), Ok(last)) = (Date::new(year, 1, 1), Date::new(year, 12, 31)) else {
        return Vec::new();
    };
    (year.saturating_sub(1)..=year)
        .filter_map(|anchor| window.dates(anchor))
        .filter(|(from, until)| *until >= first && *from <= last)
        .map(|(from, until)| {
            json!({
                "from": from.max(first).to_string(),
                "until": until.min(last).to_string(),
            })
        })
        .collect()
}

fn state_of(title: Option<&Title>, entry: Option<&Entry>) -> &'static str {
    if title.is_some_and(|title| title.held) {
        "held"
    } else if entry.is_some_and(|entry| entry.kept.is_some()) {
        "kept"
    } else if title.is_some_and(|title| title.tag.is_none()) {
        "no_poster"
    } else if entry.is_some_and(|entry| entry.failed.is_some() && entry.failed > entry.changed) {
        "failed"
    } else if entry.is_some_and(|entry| entry.changed.is_some()) {
        "changed"
    } else {
        "never_changed"
    }
}

fn rounded(confidence: f32) -> f64 {
    (f64::from(confidence) * 1000.0).round() / 1000.0
}

fn readiness(ready: Readiness) -> &'static str {
    match ready {
        Readiness::Ready => "ready",
        Readiness::Refresh => "refresh",
        Readiness::Lookup => "lookup",
        Readiness::Single => "single",
    }
}

fn pooled(poster: &Poster) -> Value {
    json!({
        "key": key_text(&poster.url),
        "provider": poster.provider,
        "language": poster.language,
        "width": poster.width,
        "height": poster.height,
        "picture": true,
    })
}

fn past(url: &str, pool: Option<&Pool>) -> Value {
    pool.and_then(|pool| pool.find(url)).map_or_else(
        || {
            json!({
                "key": key_text(url),
                "provider": guess_provider(url),
                "language": null,
                "width": null,
                "height": null,
                "picture": true,
            })
        },
        pooled,
    )
}

fn replaced(from: Option<&str>, pool: Option<&Pool>) -> Value {
    from.map_or_else(|| Value::from("original"), |url| past(url, pool))
}

fn replaced_by(journal: &Journal, id: ItemId, url: &str, pool: Option<&Pool>) -> Option<Value> {
    journal
        .runs
        .iter()
        .rev()
        .filter(|run| !run.dry_run)
        .flat_map(|run| &run.changes)
        .filter(|change| change.item == Some(id))
        .find_map(|change| change.swap.as_ref().filter(|swap| swap.to == url))
        .map(|swap| replaced(swap.from.as_deref(), pool))
}

fn on_display<'a>(
    id: ItemId,
    entry: Option<&Entry>,
    pools: &'a BTreeMap<ItemId, Pool>,
) -> (&'a str, &'a str) {
    let Some(entry) = entry else {
        return ("original", "original");
    };
    if entry.kept.is_some() {
        return ("by hand", "by hand");
    }
    let Some(url) = entry.url.as_deref().filter(|_| entry.changed.is_some()) else {
        return ("original", "original");
    };
    match pools.get(&id).and_then(|pool| pool.find(url)) {
        Some(poster) => (poster.provider.as_str(), poster.language.as_str()),
        None => (guess_provider(url).unwrap_or("unknown"), "unknown"),
    }
}

fn guess_provider(url: &str) -> Option<&'static str> {
    if url.starts_with(crate::posters::generated::PREFIX) {
        return Some("Generated");
    }
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    PROVIDER_HOSTS
        .iter()
        .find(|(domain, _)| {
            host == *domain
                || host
                    .strip_suffix(domain)
                    .is_some_and(|rest| rest.ends_with('.'))
        })
        .map(|(_, name)| *name)
}

fn mix<'a>(posters: impl Iterator<Item = (&'a str, &'a str)>) -> Value {
    let mut providers: BTreeMap<&str, usize> = BTreeMap::new();
    let mut languages: BTreeMap<&str, usize> = BTreeMap::new();
    for (provider, language) in posters {
        *providers.entry(provider).or_default() += 1;
        *languages.entry(language).or_default() += 1;
    }
    json!({ "providers": providers, "languages": languages })
}

// Build one index for the page, including later syncs outside its date range.
fn decisions(view: &View<'_>, journal: &Journal, query: &str, title: Option<ItemId>) -> Value {
    let mut effects = HashMap::new();
    for run in &journal.runs {
        for effect in &run.history.effects {
            let key = (effect.revision, effect.item, &effect.key);
            if !run.dry_run || !effects.contains_key(&key) {
                effects.insert(key, (run, effect));
            }
        }
    }
    let offset = param(query, "offset")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_default();
    let limit = 12;
    let mut total = 0;
    let mut rows = Vec::new();
    let cfg = &view.web.config.curator;
    let job = param(query, "job");
    let mut expired = false;
    for run in journal.runs.iter().rev() {
        if job.is_some_and(|job| job != run.job) {
            continue;
        }
        let history = &run.history;
        if history.cut > 0 && history.len() == 0 && run.job.starts_with("curator.") {
            expired = true;
        }
        let review = history.review.as_ref().filter(|_| cfg.classify_enabled);
        let shelves = cfg.shelves_enabled && !history.shelves.is_empty() && title.is_none();
        if !shelves
            && !review.is_some_and(|r| title.is_none_or(|id| r.scores.iter().any(|s| s.item == id)))
        {
            continue;
        }
        total += 1;
        if total <= offset || rows.len() == limit {
            continue;
        }
        let mut scores = Vec::new();
        if let Some(review) = review {
            for score in &review.scores {
                if title.is_some_and(|id| id != score.item) {
                    continue;
                }
                let info = view.catalogue().and_then(|cat| cat.get(score.item));
                let effect = effects
                    .get(&(review.revision, score.item, &score.key))
                    .filter(|_| !run.dry_run)
                    .map(|(sync, e)| {
                        json!({
                            "at": view.at(sync.started),
                            "dry_run": sync.dry_run,
                            "threshold": rounded(e.threshold),
                            "rules": e.rules,
                            "previous": e.previous,
                            "outcome": e.outcome,
                        })
                    });
                scores.push(json!({
                    "item": score.item,
                    "name": score.name,
                    "key": score.key,
                    "before": score.before.map(rounded),
                    "after": score.after.map(rounded),
                    "effect": effect,
                    "tag": info.and_then(|(title, _)| title.tag.as_ref()),
                }));
            }
        }
        let mut lineup = Vec::new();
        for event in &history.shelves {
            let shelf = &event.shelf;
            let titles = shelf.titles.as_ref().map(|ids| {
                ids.iter()
                    .map(|id| {
                        let info = view.catalogue().and_then(|cat| cat.get(*id));
                        json!({
                            "id": id,
                            "name": info.map(|(_, about)| &about.name),
                            "tag": info.and_then(|(title, _)| title.tag.as_ref()),
                        })
                    })
                    .collect::<Vec<_>>()
            });
            lineup.push(json!({
                "retired": event.retired,
                "id": shelf.id,
                "name": shelf.name,
                "created": view.at(shelf.created_at),
                "blurb": shelf.blurb,
                "model": shelf.model,
                "titles": titles,
            }));
        }
        let current = !run.dry_run
            && review.is_some_and(|r| {
                view.snap
                    .verdicts()
                    .ok()
                    .flatten()
                    .is_some_and(|v| v.generated_at == r.revision)
            });
        rows.push(json!({
            "at": view.at(run.started),
            "dry_run": run.dry_run,
            "job": run.job,
            "errors": run.errors.len() + run.errors_cut,
            "cut": history.cut,
            "current": current,
            "revision": review.map(|r| view.at(r.revision)),
            "evaluated": review.map(|r| r.evaluated),
            "model": review.map(|r| &r.model),
            "pending": review.map(|r| r.pending),
            "scores": scores,
            "shelves": lineup,
        }));
    }
    json!({"runs":rows,"offset":offset,"total":total,"limit":limit,"expired":expired})
}
