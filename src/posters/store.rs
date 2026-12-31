use std::collections::{BTreeMap, BTreeSet};
use std::{fs, io};

use bytes::Bytes;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::pool::Pool;
use super::prints::Cache;
use crate::jellyfin::Image;
use crate::model::ItemId;
use crate::state::{StateError, StateStore};

pub(crate) const ROTATION_FILE: &str = "posters/state.json";
pub(crate) const POOLS_FILE: &str = "posters/pools.json";
pub(crate) const ORIGINALS_DIR: &str = "posters/originals";
pub(crate) const PRINTS_FILE: &str = "posters/prints.json";
pub(crate) const BLACKLIST_FILE: &str = "posters/blacklist.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Rotation {
    pub items: BTreeMap<ItemId, Entry>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Content>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

impl Entry {
    pub fn rotated(
        &mut self,
        at: Timestamp,
        tag: Option<String>,
        url: String,
        content: Option<Content>,
    ) {
        self.changed = Some(at);
        self.tag = tag.filter(|_| content.is_some());
        self.url = Some(url);
        self.content = content;
        self.failed = None;
        self.next = None;
    }

    pub fn fail(&mut self, at: Timestamp, sent: bool) {
        self.failed = Some(at);
        if sent {
            self.tag = None;
        }
    }

    pub fn last_try(&self) -> Option<Timestamp> {
        self.changed.max(self.failed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Content {
    pub size: u64,
    pub fnv: u64,
}

impl Content {
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            fnv: fnv(bytes),
        }
    }
}

pub fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Pools {
    pub rules: String,
    pub items: BTreeMap<ItemId, Pool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blacklist {
    #[serde(default)]
    pub items: BTreeMap<ItemId, BTreeSet<String>>,
}

impl Blacklist {
    pub fn blocked(&self, id: ItemId) -> Option<&BTreeSet<String>> {
        self.items.get(&id).filter(|urls| !urls.is_empty())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Store<'a> {
    state: &'a StateStore,
    live: bool,
}

impl<'a> Store<'a> {
    pub fn new(state: &'a StateStore, live: bool) -> Self {
        Self { state, live }
    }

    pub fn rotation(&self) -> Result<Rotation, StateError> {
        self.state.load(ROTATION_FILE)
    }

    pub fn save_rotation(&self, rotation: &Rotation) -> Result<(), StateError> {
        self.save(ROTATION_FILE, rotation)
    }

    pub fn pools(&self) -> Result<Pools, StateError> {
        self.state.load(POOLS_FILE)
    }

    pub fn save_pools(&self, pools: &Pools) -> Result<(), StateError> {
        self.save(POOLS_FILE, pools)
    }

    pub fn blacklist(&self) -> Result<Blacklist, StateError> {
        self.state.load(BLACKLIST_FILE)
    }

    pub fn prints(&self) -> Result<Cache, StateError> {
        self.state.load(PRINTS_FILE)
    }

    pub fn save_prints(&self, cache: &Cache) -> Result<(), StateError> {
        self.save(PRINTS_FILE, cache)
    }

    pub fn has_original(&self, id: ItemId) -> Result<bool, StateError> {
        let path = self.state.path(&original_name(id))?;
        path.try_exists()
            .map_err(|source| StateError::Io { path, source })
    }

    pub fn save_original(&self, id: ItemId, image: &Image) -> Result<(), StateError> {
        if !self.live {
            return Ok(());
        }
        let mut bytes = Vec::with_capacity(image.content_type.len() + 1 + image.bytes.len());
        bytes.extend_from_slice(image.content_type.as_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice(&image.bytes);
        self.state.save_bytes(&original_name(id), &bytes)
    }

    pub fn load_original(&self, id: ItemId) -> Result<Option<Image>, StateError> {
        let name = original_name(id);
        let Some(mut bytes) = self.state.load_bytes(&name)? else {
            return Ok(None);
        };
        let header = bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or_else(|| self.state.invalid(&name, "no content type line"))?;
        let body = bytes.split_off(header + 1);
        bytes.truncate(header);
        let content_type = String::from_utf8(bytes)
            .ok()
            .filter(|content_type| content_type.starts_with("image/"))
            .ok_or_else(|| self.state.invalid(&name, "the content type is not image/*"))?;
        Ok(Some(Image {
            content_type,
            bytes: Bytes::from(body),
        }))
    }

    pub fn remove_original(&self, id: ItemId) -> Result<(), StateError> {
        if self.live {
            self.state.remove(&original_name(id))?;
        }
        Ok(())
    }

    pub fn original_ids(&self) -> Result<Vec<ItemId>, StateError> {
        let dir = self.state.path(ORIGINALS_DIR)?;
        let io_error = |source| StateError::Io {
            path: dir.clone(),
            source,
        };
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => return Err(io_error(source)),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let name = entry.map_err(io_error)?.file_name();
            if let Some(id) = name
                .to_str()
                .filter(|name| name.len() == 32)
                .and_then(|name| ItemId::parse(name).ok())
            {
                ids.push(id);
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    fn save<T: Serialize>(&self, name: &str, value: &T) -> Result<(), StateError> {
        if !self.live {
            return Ok(());
        }
        let bytes = serde_json::to_vec(value).map_err(|source| StateError::Json {
            path: self.state.dir().join(name),
            source,
        })?;
        self.state.save_bytes(name, &bytes)
    }
}

fn original_name(id: ItemId) -> String {
    format!("{ORIGINALS_DIR}/{id}")
}
