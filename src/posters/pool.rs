use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::jellyfin::RemoteImage;

const PRIOR_VOTES: f64 = 5.0;
const MIN_ASPECT_TENTHS: u64 = 13;
const MAX_ASPECT_TENTHS: u64 = 18;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Poster {
    pub url: String,
    #[serde(rename = "lang")]
    pub language: String,
    pub provider: String,
    pub width: u32,
    pub height: u32,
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
            "{}|{}|{}",
            self.languages.join(","),
            self.min_width,
            self.size
        )
    }
}

struct Ranked {
    preference: usize,
    score: f64,
    pixels: u64,
    poster: Poster,
}

impl Pool {
    pub fn build(candidates: Vec<RemoteImage>, rules: Rules<'_>, fetched: Timestamp) -> Self {
        let jellyfin_first = candidates.first().map(|image| image.url.clone());
        let mut ranked: Vec<Ranked> = candidates
            .into_iter()
            .filter_map(|image| rank(image, rules))
            .collect();
        ranked.sort_by(|a, b| {
            a.preference
                .cmp(&b.preference)
                .then(b.score.total_cmp(&a.score))
                .then(b.pixels.cmp(&a.pixels))
                .then_with(|| a.poster.url.cmp(&b.poster.url))
        });
        let mut posters: Vec<Poster> = Vec::with_capacity(rules.size);
        for entry in ranked {
            if posters.len() == rules.size {
                break;
            }
            if !posters.iter().any(|poster| poster.url == entry.poster.url) {
                posters.push(entry.poster);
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

fn rank(image: RemoteImage, rules: Rules<'_>) -> Option<Ranked> {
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
    let votes = f64::from(image.vote_count.unwrap_or(0).max(0));
    let rating = image
        .community_rating
        .filter(|rating| rating.is_finite())
        .unwrap_or(0.0)
        .max(0.0);
    Some(Ranked {
        preference,
        score: rating * votes / (votes + PRIOR_VOTES),
        pixels: u64::from(width) * u64::from(height),
        poster: Poster {
            url: image.url,
            language,
            provider: image.provider.unwrap_or_default(),
            width,
            height,
        },
    })
}
