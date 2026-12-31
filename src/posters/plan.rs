use std::collections::BTreeMap;

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;

use super::Title;
use super::pool::{Pool, Poster};
use super::print::Print;
use super::store::{self, Entry, Rotation};
use crate::model::ItemId;

#[derive(Debug, Clone)]
pub(crate) struct Calendar {
    pub(crate) today: Date,
    pub(crate) tz: TimeZone,
}

impl Calendar {
    pub(crate) fn on(at: Timestamp, tz: &TimeZone) -> Self {
        Self {
            today: at.to_zoned_datetime(tz.clone()).date(),
            tz: tz.clone(),
        }
    }

    pub(crate) fn days_since(&self, then: Timestamp) -> i64 {
        let day = then.to_zoned_datetime(self.tz.clone()).date();
        self.today.duration_since(day).as_hours() / 24
    }
}

#[derive(Debug, Default)]
pub(crate) struct Plan {
    pub(crate) due: Vec<usize>,
    pub(crate) skipped: u64,
}

pub(crate) fn plan(
    titles: &[Title],
    rotation: &Rotation,
    calendar: &Calendar,
    cooldown_days: u32,
) -> Plan {
    let mut due: Vec<(u8, Option<Timestamp>, u64, usize)> = Vec::new();
    let mut skipped = 0;
    for (index, title) in titles.iter().enumerate() {
        let Some(tag) = title.tag.as_deref().filter(|_| !title.held) else {
            skipped += 1;
            continue;
        };
        let Some(entry) = rotation.items.get(&title.id) else {
            due.push((1, None, spread(title.id), index));
            continue;
        };
        if entry.kept.is_some() || (entry.changed.is_some() && entry.tag.as_deref() != Some(tag)) {
            skipped += 1;
            continue;
        }
        if entry.next.is_some() {
            due.push((0, None, 0, index));
            continue;
        }
        let last = entry.last_try();
        if last.is_none_or(|last| calendar.days_since(last) >= i64::from(cooldown_days)) {
            due.push((1, last, spread(title.id), index));
        }
    }
    due.sort_unstable();
    Plan {
        due: due.into_iter().map(|(.., index)| index).collect(),
        skipped,
    }
}

pub(crate) fn spread(id: ItemId) -> u64 {
    store::fnv(id.to_string().as_bytes())
}

pub(crate) fn on_display<'a>(
    pool: &'a Pool,
    entry: Option<&Entry>,
    tag: Option<&str>,
) -> Option<&'a Print> {
    let set = entry
        .filter(|entry| entry.kept.is_none())
        .and_then(|entry| Some((entry.changed?, entry.url.as_deref()?)));
    let by_url = set.and_then(|(_, url)| pool.print_of(url));
    if set.is_some_and(|(changed, _)| changed > pool.fetched) {
        return by_url;
    }
    pool.shown
        .as_ref()
        .filter(|shown| tag == Some(shown.tag.as_str()))
        .map(|shown| &shown.print)
        .or(by_url)
}

pub(crate) fn choose<'a>(
    pool: &'a Pool,
    entry: Option<&Entry>,
    tag: Option<&str>,
) -> Option<&'a Poster> {
    if pool.held_by_blacklist() {
        return None;
    }
    let current = entry.and_then(|entry| entry.url.as_deref());
    if let Some(chosen) = entry.and_then(|entry| entry.next.as_deref())
        && Some(chosen) != current
        && let Some(poster) = pool.posters.iter().find(|poster| poster.url == chosen)
    {
        return Some(poster);
    }
    pool.choose(current, on_display(pool, entry, tag))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Readiness {
    Ready,
    Refresh,
    Lookup,
    Single,
}

impl Readiness {
    pub(crate) fn of(pool: Option<&Pool>, calendar: &Calendar, refresh_days: u32) -> Self {
        match pool {
            None => Self::Lookup,
            Some(pool) if calendar.days_since(pool.fetched) >= i64::from(refresh_days) => {
                Self::Refresh
            }
            Some(_) => Self::Ready,
        }
    }

    pub(crate) fn needs_lookup(self) -> bool {
        matches!(self, Self::Lookup | Self::Refresh)
    }
}

pub(crate) struct Outlook<'a> {
    pub(crate) titles: &'a [Title],
    pub(crate) rotation: &'a Rotation,
    pub(crate) pools: &'a BTreeMap<ItemId, Pool>,
    pub(crate) tz: &'a TimeZone,
    pub(crate) cooldown_days: u32,
    pub(crate) refresh_days: u32,
    pub(crate) budget: usize,
}

#[derive(Debug)]
pub(crate) struct Night {
    pub(crate) at: Timestamp,
    pub(crate) picks: Vec<(usize, Readiness)>,
    pub(crate) changes: usize,
    pub(crate) waiting: usize,
}

impl Outlook<'_> {
    pub(crate) fn forecast(&self, runs: &[Timestamp]) -> Vec<Night> {
        let mut rotation = self.rotation.clone();
        let mut nights = Vec::with_capacity(runs.len());
        for &at in runs {
            let calendar = Calendar::on(at, self.tz);
            let due = plan(self.titles, &rotation, &calendar, self.cooldown_days).due;
            let (mut picks, mut changes, mut singles) = (Vec::new(), 0, 0);
            for &index in &due {
                let Some(title) = self.titles.get(index) else {
                    continue;
                };
                let pool = self.pools.get(&title.id);
                let mut ready = Readiness::of(pool, &calendar, self.refresh_days);
                let chosen = pool.and_then(|pool| {
                    choose(pool, rotation.items.get(&title.id), title.tag.as_deref())
                });
                if ready == Readiness::Ready && chosen.is_none() {
                    ready = Readiness::Single;
                }
                if ready == Readiness::Single {
                    singles += 1;
                }
                if changes >= self.budget {
                    continue;
                }
                picks.push((index, ready));
                if ready != Readiness::Single {
                    changes += 1;
                    let url = chosen
                        .filter(|_| ready == Readiness::Ready)
                        .map(|poster| poster.url.clone());
                    let entry = rotation.items.entry(title.id).or_default();
                    entry.changed = Some(at);
                    entry.tag.clone_from(&title.tag);
                    entry.failed = None;
                    entry.next = None;
                    if url.is_some() {
                        entry.url = url;
                    }
                }
            }
            nights.push(Night {
                at,
                picks,
                changes,
                waiting: due.len().saturating_sub(changes + singles),
            });
        }
        nights
    }
}
