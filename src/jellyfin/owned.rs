use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::collections::folder_of_path;
use super::types::Listed;
use crate::model::ItemId;
use crate::state::{StateError, write_atomic};

const CLAIM_BEFORE: SignedDuration = SignedDuration::from_mins(2);
const CLAIM_AFTER: SignedDuration = SignedDuration::from_mins(10);

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Owner {
    id: ItemId,
    created: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Pending {
    folder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    started: Timestamp,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Current(Owner),
    Legacy(ItemId),
}

#[derive(Default, Deserialize)]
struct StoredFile {
    #[serde(default)]
    collections: Vec<Stored>,
    #[serde(default)]
    pending: Vec<Pending>,
}

#[derive(Serialize)]
struct StoredRef<'a> {
    collections: Vec<&'a Owner>,
    #[serde(skip_serializing_if = "<[Pending]>::is_empty")]
    pending: &'a [Pending],
}

#[derive(Default)]
struct Registry {
    collections: BTreeMap<ItemId, Owner>,
    pending: Vec<Pending>,
}

pub(super) struct Owned {
    path: PathBuf,
    registry: Mutex<Registry>,
}

impl Owned {
    pub(super) fn load(path: PathBuf) -> Result<Self, StateError> {
        let stored = match std::fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice::<StoredFile>(&bytes).map_err(|source| StateError::Json {
                    path: path.clone(),
                    source,
                })?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => StoredFile::default(),
            Err(source) => return Err(StateError::Io { path, source }),
        };
        let mut collections = BTreeMap::new();
        let mut legacy = Vec::new();
        for entry in stored.collections {
            match entry {
                Stored::Current(entry) => {
                    collections.insert(entry.id, entry);
                }
                Stored::Legacy(id) => legacy.push(id.to_string()),
            }
        }
        if !legacy.is_empty() {
            warn!(
                collections = legacy.join(", "),
                "collections recorded without a creation time are no longer treated as vetrina's"
            );
        }
        Ok(Self {
            path,
            registry: Mutex::new(Registry {
                collections,
                pending: stored.pending,
            }),
        })
    }

    pub(super) fn knows(&self, id: ItemId) -> bool {
        self.lock().collections.contains_key(&id)
    }

    pub(super) fn matches(
        &self,
        id: ItemId,
        created: Option<Timestamp>,
        scope: Option<&str>,
    ) -> bool {
        let Some(created) = created else {
            return false;
        };
        self.lock().collections.get(&id).is_some_and(|entry| {
            entry.created.as_second() == created.as_second()
                && (scope.is_none() || entry.scope.as_deref() == scope)
        })
    }

    pub(super) fn path_of(&self, id: ItemId) -> Option<String> {
        self.lock()
            .collections
            .get(&id)
            .and_then(|entry| entry.path.clone())
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.lock().pending.is_empty()
    }

    pub(super) fn begin(&self, folder: &str, scope: Option<&str>) -> Result<(), StateError> {
        let mut registry = self.lock();
        registry.pending.push(Pending {
            folder: folder.to_owned(),
            scope: scope.map(str::to_owned),
            started: Timestamp::now(),
        });
        self.persist(&registry)
    }

    pub(super) fn abandon(&self, folder: &str, scope: Option<&str>) -> Result<(), StateError> {
        let mut registry = self.lock();
        if take_pending(&mut registry, folder, scope) {
            self.persist(&registry)?;
        }
        Ok(())
    }

    pub(super) fn commit(
        &self,
        folder: &str,
        scope: Option<&str>,
        id: ItemId,
        created: Timestamp,
        path: Option<String>,
    ) -> Result<(), StateError> {
        let mut registry = self.lock();
        take_pending(&mut registry, folder, scope);
        registry.collections.insert(
            id,
            Owner {
                id,
                created,
                scope: scope.map(str::to_owned),
                path,
            },
        );
        self.persist(&registry)
    }

    pub(super) fn remove(&self, id: ItemId) -> Result<(), StateError> {
        let mut registry = self.lock();
        if registry.collections.remove(&id).is_some() {
            self.persist(&registry)?;
        }
        Ok(())
    }

    pub(super) fn reconcile(&self, listed: &[Listed]) -> Result<(), StateError> {
        let mut registry = self.lock();
        if registry.pending.is_empty() {
            return Ok(());
        }
        let now = Timestamp::now();
        let pending = std::mem::take(&mut registry.pending);
        let before = pending.len();
        for intent in pending {
            let earliest = intent.started - CLAIM_BEFORE;
            let latest = intent.started + CLAIM_AFTER;
            let found = listed.iter().find_map(|listed| {
                let created = listed.date_created?;
                let path = listed.path.as_deref()?;
                (folder_of_path(path) == intent.folder && created >= earliest && created <= latest)
                    .then(|| (listed.id, created, path.to_owned()))
            });
            match found {
                Some((id, created, path)) => {
                    if let Entry::Vacant(slot) = registry.collections.entry(id) {
                        info!(%id, folder = %intent.folder, "claiming a collection whose creation was interrupted");
                        slot.insert(Owner {
                            id,
                            created,
                            scope: intent.scope,
                            path: Some(path),
                        });
                    }
                }
                None if now > latest => {
                    info!(folder = %intent.folder, "an interrupted collection creation never reached Jellyfin");
                }
                None => registry.pending.push(intent),
            }
        }
        if registry.pending.len() == before {
            return Ok(());
        }
        self.persist(&registry)
    }

    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn persist(&self, registry: &Registry) -> Result<(), StateError> {
        let stored = StoredRef {
            collections: registry.collections.values().collect(),
            pending: &registry.pending,
        };
        let bytes = serde_json::to_vec_pretty(&stored).map_err(|source| StateError::Json {
            path: self.path.clone(),
            source,
        })?;
        write_atomic(&self.path, &bytes)
    }
}

fn take_pending(registry: &mut Registry, folder: &str, scope: Option<&str>) -> bool {
    match registry
        .pending
        .iter()
        .position(|intent| intent.folder == folder && intent.scope.as_deref() == scope)
    {
        Some(at) => {
            registry.pending.remove(at);
            true
        }
        None => false,
    }
}
