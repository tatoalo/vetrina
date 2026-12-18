use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::task::{JoinSet, spawn_blocking};
use tracing::{debug, warn};

use super::pool::Poster;
use super::print::Print;
use super::store::Store;
use crate::jellyfin::Client;
use crate::model::{ImageType, ItemId};
use crate::remote::{self, image_type};
use crate::report::describe;

pub(crate) const AT_ONCE: usize = 4;
const LIMIT: usize = 2 << 20;
const KEPT: usize = 8000;
const SHOWN_WIDTH: u32 = 400;
const JPEG: &str = "image/jpeg";

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Cache {
    #[serde(default)]
    pub prints: BTreeMap<String, Cached>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cached {
    pub used: Timestamp,
    pub print: Print,
}

pub(crate) struct Prints {
    client: Option<reqwest::Client>,
    cache: Cache,
    now: Timestamp,
    changed: bool,
}

impl Prints {
    pub(crate) fn open(store: &Store<'_>) -> Self {
        let cache = store.prints().unwrap_or_else(|error| {
            warn!(%error, "the poster fingerprint cache is unreadable; starting a new one");
            Cache::default()
        });
        let client = remote::client()
            .inspect_err(
                |error| warn!(%error, "cannot fetch small posters; look-alikes are not set aside"),
            )
            .ok();
        Self {
            client,
            cache,
            now: Timestamp::now(),
            changed: false,
        }
    }

    pub(crate) async fn of(&mut self, posters: &[Poster]) -> Vec<Option<Print>> {
        let mut found = vec![None; posters.len()];
        let mut fetching = JoinSet::new();
        for (at, poster) in posters.iter().enumerate() {
            let Some(address) = poster.small() else {
                continue;
            };
            if let Some(cached) = self.cache.prints.get_mut(&address) {
                cached.used = self.now;
                self.changed = true;
                found[at] = Some(cached.print.clone());
            } else if let Some(client) = self.client.clone() {
                fetching.spawn(async move {
                    let print = fetch(&client, &address).await;
                    (at, address, print)
                });
            }
        }
        while let Some(done) = fetching.join_next().await {
            let Ok((at, address, Some(print))) = done else {
                continue;
            };
            self.cache.prints.insert(
                address,
                Cached {
                    used: self.now,
                    print: print.clone(),
                },
            );
            self.changed = true;
            found[at] = Some(print);
        }
        found
    }

    pub(crate) async fn on_display(&self, client: &Client, id: ItemId) -> Option<Print> {
        let image = client
            .resized_image(id, ImageType::Primary, SHOWN_WIDTH)
            .await
            .inspect_err(|error| {
                debug!(item = %id, error = %describe(error), "cannot read the poster on display");
            })
            .ok()??;
        if image_type(&image.content_type) != Some(JPEG) {
            return None;
        }
        spawn_blocking(move || Print::of_jpeg(&image.bytes))
            .await
            .ok()
            .flatten()
    }

    pub(crate) fn save(mut self, store: &Store<'_>) -> Result<(), crate::state::StateError> {
        if !self.changed {
            return Ok(());
        }
        let excess = self.cache.prints.len().saturating_sub(KEPT);
        if excess > 0 {
            let mut oldest: Vec<(Timestamp, String)> = self
                .cache
                .prints
                .iter()
                .map(|(address, cached)| (cached.used, address.clone()))
                .collect();
            oldest.sort_unstable();
            for (_, address) in oldest.into_iter().take(excess) {
                self.cache.prints.remove(&address);
            }
        }
        store.save_prints(&self.cache)
    }
}

async fn fetch(client: &reqwest::Client, address: &str) -> Option<Print> {
    let (content_type, bytes) = remote::fetch(client, address, LIMIT)
        .await
        .inspect_err(|error| debug!(%address, %error, "cannot fetch a small poster"))
        .ok()?;
    if content_type != JPEG {
        debug!(%address, content_type, "a small poster that is not a JPEG has no fingerprint");
        return None;
    }
    spawn_blocking(move || Print::of_jpeg(&bytes))
        .await
        .ok()
        .flatten()
}
