use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::print::Print;
use crate::jellyfin::RemoteImage;
use crate::remote::small;

const PRIOR_VOTES: f64 = 5.0;
const MIN_ASPECT_TENTHS: u64 = 13;
const MAX_ASPECT_TENTHS: u64 = 18;
const MAIN_SHARE: usize = 3;
const EXAMINED_PER_PLACE: usize = 5;
const WIDE_ENOUGH: u32 = 1000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Poster {
    pub url: String,
    #[serde(rename = "lang")]
    pub language: String,
    pub provider: String,
    pub width: u32,
    pub height: u32,
    #[serde(default, rename = "thumb", skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub print: Option<Print>,
}

impl Poster {
    pub fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    pub fn small(&self) -> Option<String> {
        self.thumbnail.clone().or_else(|| small(&self.url))
    }

    pub fn describe(&self) -> String {
        let language = if self.language.is_empty() {
            "textless"
        } else {
            &self.language
        };
        let provider = if self.provider.is_empty() {
            "unknown provider"
        } else {
            &self.provider
        };
        format!("{language}, {provider}, {}x{}", self.width, self.height)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pool {
    pub fetched: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jellyfin_pick: Option<usize>,
    #[serde(default)]
    prefer_first: bool,
    #[serde(skip)]
    blocked_single: bool,
    pub posters: Vec<Poster>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aside: Vec<Aside>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown: Option<Shown>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub examined: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Aside {
    #[serde(flatten)]
    pub poster: Poster,
    pub alike: String,
    pub distance: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shown {
    pub tag: String,
    pub print: Print,
}

#[derive(Debug, Clone, Copy)]
pub struct Rules<'a> {
    pub languages: &'a [String],
    pub priority: &'a [String],
    pub min_width: u32,
    pub size: usize,
    pub amp: bool,
}

impl Rules<'_> {
    pub fn fingerprint(&self) -> String {
        format!(
            "mix{MAIN_SHARE}|thumbs|alike|{:?}|{}|{}|{}{}",
            self.priority,
            self.languages.join(","),
            self.min_width,
            self.size,
            if self.amp { "|amp" } else { "" }
        )
    }
}

struct Ranked {
    quality: f64,
    pixels: u64,
    poster: Poster,
}

pub struct Ranking<'a> {
    rules: Rules<'a>,
    pub posters: Vec<Poster>,
    first: Option<String>,
}

impl<'a> Ranking<'a> {
    pub fn of(candidates: Vec<RemoteImage>, rules: Rules<'a>) -> Self {
        let first = candidates.first().map(|image| image.url.clone());
        let mut languages: Vec<Vec<Ranked>> = rules.languages.iter().map(|_| Vec::new()).collect();
        for image in candidates {
            if let Some((preference, ranked)) = rank(image, rules) {
                languages[preference].push(ranked);
            }
        }
        let mut turns = languages
            .into_iter()
            .map(|ranked| provider_turns(ranked, rules.priority));
        let main = turns.next().unwrap_or_default();
        let other = turns.next().unwrap_or_default();
        let bound = rules.size.saturating_mul(EXAMINED_PER_PLACE);
        let mut posters: Vec<Poster> = Vec::with_capacity(bound);
        for poster in share(main, other).into_iter().chain(turns.flatten()) {
            if posters.len() == bound {
                break;
            }
            if !posters.iter().any(|kept| kept.url == poster.url) {
                posters.push(poster);
            }
        }
        Self {
            posters,
            first,
            rules,
        }
    }
}

pub struct Sorting<'a> {
    prefer_first: bool,
    rules: Rules<'a>,
    first: Option<String>,
    kept: Vec<Poster>,
    aside: Vec<Aside>,
    examined: usize,
}

impl<'a> Sorting<'a> {
    pub fn new(ranking: &Ranking<'a>) -> Self {
        Self {
            prefer_first: ranking
                .posters
                .first()
                .is_some_and(|p| provider_rank(ranking.rules.priority, &p.provider).is_some()),
            rules: ranking.rules,
            first: ranking.first.clone(),
            kept: Vec::with_capacity(ranking.rules.size),
            aside: Vec::new(),
            examined: 0,
        }
    }

    pub fn wants(&self, poster: &Poster) -> bool {
        self.kept.len() < self.rules.size
            || self
                .kept
                .iter()
                .any(|kept| self.preference(poster) > self.preference(kept))
    }

    pub fn offer(&mut self, mut poster: Poster, print: Option<Print>) {
        self.examined += 1;
        poster.print = print;
        let alike: Vec<usize> = poster.print.as_ref().map_or_else(Vec::new, |print| {
            self.kept
                .iter()
                .enumerate()
                .filter(|(_, kept)| {
                    kept.print
                        .as_ref()
                        .is_some_and(|kept| Print::alike(kept.distance(print)))
                })
                .map(|(at, _)| at)
                .collect()
        });
        let Some(&slot) = alike.first() else {
            if self.kept.len() < self.rules.size {
                self.kept.push(poster);
            }
            return;
        };
        let mut group: Vec<Poster> = alike.iter().rev().map(|&at| self.kept.remove(at)).collect();
        group.reverse();
        group.push(poster);
        let best = (1..group.len()).fold(0, |best, at| {
            if self.preference(&group[at]) > self.preference(&group[best]) {
                at
            } else {
                best
            }
        });
        let winner = group.remove(best);
        for loser in group {
            for earlier in self
                .aside
                .iter_mut()
                .filter(|earlier| earlier.alike == loser.url)
            {
                earlier.alike.clone_from(&winner.url);
                earlier.distance = between(&earlier.poster, &winner);
            }
            self.aside.push(Aside {
                alike: winner.url.clone(),
                distance: between(&loser, &winner),
                poster: loser,
            });
        }
        self.kept.insert(slot, winner);
    }

    fn preference(&self, poster: &Poster) -> (bool, Reverse<usize>, u64, Reverse<usize>) {
        let language = self
            .rules
            .languages
            .iter()
            .position(|language| *language == poster.language)
            .unwrap_or(usize::MAX);
        (
            poster.width >= WIDE_ENOUGH,
            Reverse(language),
            poster.pixels(),
            Reverse(provider_rank(self.rules.priority, &poster.provider).unwrap_or(usize::MAX)),
        )
    }

    pub fn finish(mut self, fetched: Timestamp, shown: Option<Shown>) -> Pool {
        let first = self.first.map(|url| {
            self.aside
                .iter()
                .find(|aside| aside.poster.url == url)
                .map_or(url, |aside| aside.alike.clone())
        });
        let jellyfin_pick =
            first.and_then(|url| self.kept.iter().position(|poster| poster.url == url));
        for aside in &mut self.aside {
            aside.poster.print = None;
        }
        Pool {
            fetched,
            jellyfin_pick,
            prefer_first: self.prefer_first,
            blocked_single: false,
            posters: self.kept,
            aside: self.aside,
            shown,
            source: None,
            examined: self.examined,
        }
    }
}

impl Pool {
    // A generated poster can be ready before the first remote lookup.
    pub(crate) fn unfetched() -> Self {
        Self {
            fetched: Timestamp::UNIX_EPOCH,
            jellyfin_pick: None,
            prefer_first: false,
            blocked_single: false,
            posters: Vec::new(),
            aside: Vec::new(),
            shown: None,
            source: None,
            examined: 0,
        }
    }

    pub fn all(&self) -> impl Iterator<Item = &Poster> {
        self.posters
            .iter()
            .chain(self.aside.iter().map(|aside| &aside.poster))
    }

    pub fn find(&self, url: &str) -> Option<&Poster> {
        self.all().find(|poster| poster.url == url)
    }

    pub fn without_blocked(&self, blocked: Option<&BTreeSet<String>>) -> Pool {
        let Some(blocked) = blocked.filter(|blocked| !blocked.is_empty()) else {
            return self.clone();
        };
        let removed = self
            .posters
            .iter()
            .filter(|poster| blocked.contains(&poster.url))
            .count();
        let aside_blocked = self
            .aside
            .iter()
            .any(|aside| blocked.contains(&aside.poster.url) || blocked.contains(&aside.alike));
        if removed == 0 && !aside_blocked {
            return self.clone();
        }
        let pick = self
            .jellyfin_pick
            .and_then(|at| self.posters.get(at))
            .map(|poster| poster.url.clone());
        let mut filtered = self.clone();
        filtered
            .posters
            .retain(|poster| !blocked.contains(&poster.url));
        filtered.aside.retain(|aside| {
            !blocked.contains(&aside.poster.url) && !blocked.contains(&aside.alike)
        });
        filtered.jellyfin_pick =
            pick.and_then(|url| filtered.posters.iter().position(|poster| poster.url == url));
        filtered.blocked_single |= removed > 0 && filtered.posters.len() < 2;
        filtered
    }

    pub fn held_by_blacklist(&self) -> bool {
        self.blocked_single
    }

    pub fn choose(&self, current: Option<&str>, shown: Option<&Print>) -> Option<&Poster> {
        if self.blocked_single {
            return None;
        }
        let count = self.posters.len();
        // A single candidate is a known alternative when switching to a
        // generated poster or leaving one that was withdrawn.
        if count < 2
            && !current.is_some_and(|url| url.starts_with(super::generated::PREFIX))
            && !self
                .posters
                .first()
                .is_some_and(|p| p.url.starts_with(super::generated::PREFIX))
        {
            return None;
        }
        let at = match current {
            Some(url) => self.posters.iter().position(|poster| poster.url == url),
            // Jellyfin's first result is only a guess about the original.
            // If we can compare it directly, let the fingerprint decide.
            None if shown.is_some()
                && self
                    .jellyfin_pick
                    .and_then(|at| self.posters.get(at))
                    .is_some_and(|p| p.print.is_some()) =>
            {
                None
            }
            None if self.prefer_first && self.jellyfin_pick != Some(0) => None,
            None => self.jellyfin_pick,
        };
        let twin = shown.and_then(|shown| {
            self.posters
                .iter()
                .position(|poster| poster.print.as_ref() == Some(shown))
        });
        let start = at.map_or(0, |index| index + 1);
        (start..start + count)
            .map(|index| index % count)
            .filter(|index| Some(*index) != at && Some(*index) != twin)
            .map(|index| &self.posters[index])
            .find(|poster| {
                // Remote winners were compared during sorting. Local artwork
                // joins later and still needs comparison in either direction.
                (twin.is_some_and(|i| !self.posters[i].url.starts_with(super::generated::PREFIX))
                    && !poster.url.starts_with(super::generated::PREFIX))
                    || !shown
                        .zip(poster.print.as_ref())
                        .is_some_and(|(shown, print)| Print::alike(shown.distance(print)))
            })
    }

    pub fn print_of(&self, url: &str) -> Option<&Print> {
        let url = self
            .aside
            .iter()
            .find(|aside| aside.poster.url == url)
            .map_or(url, |aside| aside.alike.as_str());
        self.posters
            .iter()
            .find(|poster| poster.url == url)?
            .print
            .as_ref()
    }
}

fn between(poster: &Poster, kept: &Poster) -> f32 {
    poster
        .print
        .as_ref()
        .zip(kept.print.as_ref())
        .map_or(1.0, |(print, kept)| rounded(print.distance(kept)))
}

fn rounded(distance: f32) -> f32 {
    (distance * 1000.0).round() / 1000.0
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn provider_rank(priority: &[String], name: &str) -> Option<usize> {
    priority
        .iter()
        .position(|preferred| preferred.trim().eq_ignore_ascii_case(name))
}

fn provider_turns(ranked: Vec<Ranked>, priority: &[String]) -> Vec<Poster> {
    let mut providers: BTreeMap<String, Vec<Ranked>> = BTreeMap::new();
    for entry in ranked {
        providers
            .entry(entry.poster.provider.clone())
            .or_default()
            .push(entry);
    }
    let mut providers: Vec<Vec<Ranked>> = providers.into_values().collect();
    providers.sort_by_key(|entries| {
        let rank = provider_rank(priority, &entries[0].poster.provider);
        (rank.unwrap_or(usize::MAX), Reverse(entries.len()))
    });
    let mut queues: Vec<_> = providers
        .into_iter()
        .map(|mut entries| {
            entries.sort_by(|a, b| {
                b.quality
                    .total_cmp(&a.quality)
                    .then(b.pixels.cmp(&a.pixels))
            });
            entries.into_iter()
        })
        .collect();
    let mut turns = Vec::new();
    loop {
        let before = turns.len();
        turns.extend(
            queues
                .iter_mut()
                .filter_map(|queue| queue.next())
                .map(|entry| entry.poster),
        );
        if turns.len() == before {
            return turns;
        }
    }
}

fn share(main: Vec<Poster>, other: Vec<Poster>) -> Vec<Poster> {
    let (mut main, mut other) = (main.into_iter(), other.into_iter());
    let mut shared = Vec::new();
    loop {
        let before = shared.len();
        shared.extend(main.by_ref().take(MAIN_SHARE));
        shared.extend(other.next());
        if shared.len() == before {
            return shared;
        }
    }
}

fn rank(image: RemoteImage, rules: Rules<'_>) -> Option<(usize, Ranked)> {
    let language = image
        .language
        .as_deref()
        .unwrap_or_default()
        .trim()
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let preference = rules
        .languages
        .iter()
        .position(|wanted| *wanted == language)?;
    let width = u32::try_from(image.width?).ok()?;
    let height = u32::try_from(image.height?).ok()?;
    let portrait = (u64::from(width) * MIN_ASPECT_TENTHS..=u64::from(width) * MAX_ASPECT_TENTHS)
        .contains(&(u64::from(height) * 10));
    if width == 0 || width < rules.min_width || !portrait {
        return None;
    }
    let rating = image
        .community_rating
        .filter(|rating| rating.is_finite())
        .unwrap_or(0.0)
        .max(0.0);
    let quality = image.vote_count.map_or(rating, |votes| {
        let votes = f64::from(votes.max(0));
        rating * votes / (votes + PRIOR_VOTES)
    });
    Some((
        preference,
        Ranked {
            quality,
            pixels: u64::from(width) * u64::from(height),
            poster: Poster {
                url: image.url,
                language,
                provider: image.provider.unwrap_or_default(),
                width,
                height,
                thumbnail: image.thumbnail_url.filter(|url| !url.trim().is_empty()),
                print: None,
            },
        },
    ))
}
