use std::collections::BTreeMap;

use anyhow::ensure;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::pool::{Pool, Poster};
use super::store::fnv;
use crate::jellyfin::Image;
use crate::model::ItemId;
use crate::state::StateStore;

// One chat completion and one image request. Neither is retried.
pub(crate) const REQUESTS_PER_POSTER: u32 = 2;
pub(crate) const OPT_IN: &str = "posters/generation.json";

// A changed endpoint or model needs fresh consent before spending credits.
pub(crate) fn setting(cfg: &crate::config::Config) -> Option<String> {
    let c = &cfg.curator;
    if !cfg.posters.enabled || !cfg.web.enabled || !cfg.web.actions || !c.enabled || cfg.dry_run {
        return None;
    }
    let chosen = (
        c.base_url.as_ref()?.as_str(),
        c.model.as_ref()?,
        c.image_model.as_ref()?,
        format!("{:?}", c.image_api),
    );
    let identity = match &c.image_base_url {
        None => serde_json::to_vec(&chosen),
        Some(image) => serde_json::to_vec(&(chosen, image.as_str())),
    }
    .ok()?;
    Some(format!("{:016x}", fnv(&identity)))
}

pub(crate) const FILE: &str = "posters/artwork.json";
pub(crate) const PREFIX: &str = "vetrina:";
// A null entry reserves an attempt before either billable request. It also
// prevents a later charge after an interruption, a failure or a withdrawal.
pub(crate) type Artwork = BTreeMap<ItemId, Option<Print>>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Print {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<super::print::Print>,
    pub key: String,
    pub model: String,
    pub created: Timestamp,
    pub width: u32,
    pub height: u32,
}

impl Print {
    pub fn path(&self, id: ItemId) -> String {
        format!(
            "posters/generated/{id}-{:016x}.jpg",
            fnv(self.key.as_bytes())
        )
    }

    pub fn url(&self, id: ItemId) -> String {
        format!("{PREFIX}{id}:{}", self.key)
    }

    pub fn poster(&self, id: ItemId) -> Poster {
        Poster {
            url: self.url(id),
            provider: "Generated".into(),
            language: String::new(),
            width: self.width,
            height: self.height,
            thumbnail: None,
            print: self.fingerprint.clone(),
        }
    }

    pub fn bytes(&self, state: &StateStore, id: ItemId) -> anyhow::Result<Vec<u8>> {
        let bytes = state
            .load_bytes(&self.path(id))?
            .ok_or_else(|| anyhow::anyhow!("missing local artwork"))?;
        ensure!(
            format!("{:016x}", fnv(&bytes)) == self.key,
            "local artwork has changed"
        );
        Ok(bytes)
    }
}

pub(crate) fn merge(art: &Artwork, id: ItemId, pool: &Pool) -> Option<Pool> {
    let print = art.get(&id)?.as_ref()?;
    let mut merged = pool.clone();
    merged.posters.push(print.poster(id));
    Some(merged)
}

pub(crate) fn read(
    state: &StateStore,
    art: &Artwork,
    id: ItemId,
    url: &str,
) -> anyhow::Result<Image> {
    let print = art
        .get(&id)
        .and_then(Option::as_ref)
        .filter(|print| print.url(id) == url)
        .ok_or_else(|| anyhow::anyhow!("no matching generated poster"))?;
    Ok(Image {
        content_type: "image/jpeg".into(),
        bytes: print.bytes(state, id)?.into(),
    })
}
