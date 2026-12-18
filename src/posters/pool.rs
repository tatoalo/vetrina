use std::cmp::Reverse;
use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::jellyfin::RemoteImage;

const PRIOR_VOTES: f64 = 5.0;
const MIN_ASPECT_TENTHS: u64 = 13;
const MAX_ASPECT_TENTHS: u64 = 18;
const MAIN_SHARE: usize = 3;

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
}

impl Poster {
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
    pub posters: Vec<Poster>,
}

#[derive(Debug, Clone, Copy)]
pub struct Rules<'a> {
    pub languages: &'a [String],
    pub min_width: u32,
    pub size: usize,
}

impl Rules<'_> {
    pub fn fingerprint(&self) -> String {
        format!(
            "mix{MAIN_SHARE}|thumbs|{}|{}|{}",
            self.languages.join(","),
            self.min_width,
            self.size
        )
    }
}

struct Ranked {
    quality: f64,
    pixels: u64,
    poster: Poster,
}

impl Pool {
    pub fn build(candidates: Vec<RemoteImage>, rules: Rules<'_>, fetched: Timestamp) -> Self {
        let jellyfin_first = candidates.first().map(|image| image.url.clone());
        let mut languages: Vec<Vec<Ranked>> = rules.languages.iter().map(|_| Vec::new()).collect();
        for image in candidates {
            if let Some((preference, ranked)) = rank(image, rules) {
                languages[preference].push(ranked);
            }
        }
        let mut turns = languages.into_iter().map(provider_turns);
        let main = turns.next().unwrap_or_default();
        let other = turns.next().unwrap_or_default();
        let mut posters: Vec<Poster> = Vec::with_capacity(rules.size);
        for poster in share(main, other).into_iter().chain(turns.flatten()) {
            if posters.len() == rules.size {
                break;
            }
            if !posters.iter().any(|kept| kept.url == poster.url) {
                posters.push(poster);
            }
        }
        let jellyfin_pick =
            jellyfin_first.and_then(|url| posters.iter().position(|poster| poster.url == url));
        Self {
            fetched,
            jellyfin_pick,
            posters,
        }
    }

    pub fn next(&self, current: Option<&str>) -> Option<&Poster> {
        let count = self.posters.len();
        if count < 2 {
            return None;
        }
        let at = match current {
            Some(url) => self.posters.iter().position(|poster| poster.url == url),
            None => self.jellyfin_pick,
        };
        self.posters.get(at.map_or(0, |index| (index + 1) % count))
    }
}

fn provider_turns(ranked: Vec<Ranked>) -> Vec<Poster> {
    let mut providers: BTreeMap<String, Vec<Ranked>> = BTreeMap::new();
    for entry in ranked {
        providers
            .entry(entry.poster.provider.clone())
            .or_default()
            .push(entry);
    }
    let mut providers: Vec<Vec<Ranked>> = providers.into_values().collect();
    providers.sort_by_key(|entries| Reverse(entries.len()));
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
            },
        },
    ))
}
