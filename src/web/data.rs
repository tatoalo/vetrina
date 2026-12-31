use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, Instant, SystemTime};

use tracing::debug;

use super::Fault;
use crate::curator::shelves;
use crate::http::Http;
use crate::jellyfin::{Client, ItemField, ItemSummary, Mode, Settings};
use crate::journal::{JOURNAL_FILE, Journal};
use crate::model::{CollectionId, ImageType, ItemId, ItemKind, SeasonKey};
use crate::posters::Title;
use crate::posters::generated::{self, Artwork};
use crate::posters::pool::{Pool, Poster};
use crate::posters::store::{
    BLACKLIST_FILE, Blacklist, ORIGINALS_DIR, POOLS_FILE, Pools, ROTATION_FILE, Rotation, fnv,
};
use crate::report::describe;
use crate::seasons::{COLLECTIONS_FILE, Recorded};
use crate::state::StateStore;
use crate::verdicts::{VERDICTS_FILE, Verdicts};

const WATCHED: [&str; 12] = [
    generated::OPT_IN,
    crate::posters::PRIORITY_FILE,
    crate::posters::SOURCES_FILE,
    BLACKLIST_FILE,
    generated::FILE,
    ROTATION_FILE,
    POOLS_FILE,
    JOURNAL_FILE,
    VERDICTS_FILE,
    COLLECTIONS_FILE,
    shelves::STATE_FILE,
    ORIGINALS_DIR,
];
const LIVE_FOR: Duration = Duration::from_secs(300);
const RETRY_AFTER: Duration = Duration::from_secs(30);
static NO_POOLS: BTreeMap<ItemId, Pool> = BTreeMap::new();

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stamp(Vec<Option<(u64, SystemTime, u64)>>);

impl Stamp {
    pub(super) fn of(state: &StateStore) -> Self {
        Self(
            WATCHED
                .iter()
                .map(|name| {
                    let meta = fs::metadata(state.path(name).ok()?).ok()?;
                    Some((meta.ino(), meta.modified().ok()?, meta.len()))
                })
                .collect(),
        )
    }
}

pub(super) struct Remote {
    pub(super) url: String,
    pub(super) thumbnail: Option<String>,
}

pub(super) struct Snapshot {
    pub(super) stamp: Stamp,
    rotation: Result<Rotation, String>,
    pools: Result<Pools, String>,
    pub(super) artwork: Result<Artwork, String>,
    pools_current: bool,
    pub(super) priority: Vec<String>,
    pub(super) amp: bool,
    journal: Result<Journal, String>,
    verdicts: Result<Option<Verdicts>, String>,
    collections: Result<BTreeMap<SeasonKey, Recorded>, String>,
    shelves: Result<shelves::State, String>,
    originals: Result<BTreeMap<ItemId, u64>, String>,
    blacklisted: BTreeMap<ItemId, Vec<Poster>>,
    remote: HashMap<u64, Remote>,
}

impl Snapshot {
    pub(super) fn load(
        state: &StateStore,
        stamp: Stamp,
        fingerprint: &str,
        priority: Vec<String>,
        amp: bool,
    ) -> Self {
        let rotation = state
            .load::<Rotation>(ROTATION_FILE)
            .map_err(|error| describe(&error));
        let mut pools = state
            .load::<Pools>(POOLS_FILE)
            .map_err(|error| describe(&error));
        let artwork = state
            .load::<Artwork>(generated::FILE)
            .map_err(|error| describe(&error));
        if let (Ok(pools), Ok(art)) = (&mut pools, &artwork) {
            for (&id, print) in art {
                if let Some(print) = print {
                    let pool = pools.items.entry(id).or_insert_with(Pool::unfetched);
                    pool.posters.push(print.poster(id));
                }
            }
        }
        let journal = state
            .load::<Journal>(JOURNAL_FILE)
            .map_err(|error| describe(&error));
        let blacklist = state.load::<Blacklist>(BLACKLIST_FILE);
        if let Err(error) = &blacklist {
            debug!(error = %describe(error), "the poster blacklist is unreadable; ignoring it");
        }
        let mut remote = HashMap::new();
        for poster in pools
            .iter()
            .flat_map(|pools| pools.items.values())
            .flat_map(Pool::all)
        {
            remote.insert(
                key(&poster.url),
                Remote {
                    url: poster.url.clone(),
                    thumbnail: poster.thumbnail.clone(),
                },
            );
        }
        let mut blacklisted = BTreeMap::new();
        if let (Ok(pools), Ok(blacklist)) = (&mut pools, &blacklist) {
            for (&id, pool) in &mut pools.items {
                let Some(blocked) = blacklist.blocked(id) else {
                    continue;
                };
                let removed: Vec<Poster> = pool
                    .all()
                    .filter(|poster| blocked.contains(&poster.url))
                    .cloned()
                    .collect();
                if !removed.is_empty() {
                    blacklisted.insert(id, removed);
                }
                *pool = pool.without_blocked(Some(blocked));
            }
        }
        let swapped = journal
            .iter()
            .flat_map(|journal| &journal.runs)
            .flat_map(|run| &run.changes)
            .filter_map(|change| change.swap.as_ref())
            .flat_map(|swap| {
                [
                    (swap.from.as_ref(), swap.from_thumb.as_ref()),
                    (Some(&swap.to), swap.to_thumb.as_ref()),
                ]
            })
            .filter_map(|(url, thumbnail)| Some((url?, thumbnail)));
        let set = rotation
            .iter()
            .flat_map(|rotation| rotation.items.values())
            .filter_map(|entry| Some((entry.url.as_ref()?, None)));
        for (url, thumbnail) in swapped.chain(set) {
            let known = remote.entry(key(url)).or_insert_with(|| Remote {
                url: url.clone(),
                thumbnail: None,
            });
            if known.thumbnail.is_none() {
                known.thumbnail = thumbnail.cloned();
            }
        }
        Self {
            stamp,
            priority,
            amp,
            artwork,
            pools_current: pools.as_ref().is_ok_and(|pools| pools.rules == fingerprint),
            rotation,
            pools,
            journal,
            verdicts: Verdicts::load(state).map_err(|error| describe(&error)),
            collections: state
                .load(COLLECTIONS_FILE)
                .map_err(|error| describe(&error)),
            shelves: state
                .load(shelves::STATE_FILE)
                .map_err(|error| describe(&error)),
            originals: originals(state),
            blacklisted,
            remote,
        }
    }

    pub(super) fn rotation(&self) -> Result<&Rotation, Fault> {
        self.rotation.as_ref().map_err(Fault::state)
    }

    pub(super) fn journal(&self) -> Result<&Journal, Fault> {
        self.journal.as_ref().map_err(Fault::state)
    }

    pub(super) fn verdicts(&self) -> Result<Option<&Verdicts>, Fault> {
        self.verdicts
            .as_ref()
            .map(Option::as_ref)
            .map_err(Fault::state)
    }

    pub(super) fn collections(&self) -> Result<&BTreeMap<SeasonKey, Recorded>, Fault> {
        self.collections.as_ref().map_err(Fault::state)
    }

    pub(super) fn shelves(&self) -> Result<&shelves::State, Fault> {
        self.shelves.as_ref().map_err(Fault::state)
    }

    pub(super) fn originals(&self) -> Result<&BTreeMap<ItemId, u64>, Fault> {
        self.originals.as_ref().map_err(Fault::state)
    }

    pub(super) fn pools(&self) -> &BTreeMap<ItemId, Pool> {
        self.pools.as_ref().map_or(&NO_POOLS, |pools| &pools.items)
    }

    pub(super) fn usable_pools(&self) -> &BTreeMap<ItemId, Pool> {
        if self.pools_current {
            self.pools()
        } else {
            &NO_POOLS
        }
    }

    pub(super) fn providers(&self, config: &crate::posters::Config) -> Vec<String> {
        let mut providers: Vec<String> = Vec::new();
        let candidates = self
            .pools()
            .values()
            .flat_map(Pool::all)
            .filter(|p| !p.url.starts_with(generated::PREFIX))
            .map(|p| &p.provider);
        for name in self
            .priority
            .iter()
            .chain(&config.provider_priority)
            .chain(candidates)
        {
            if !name.trim().is_empty()
                && !providers
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(name))
            {
                providers.push(name.clone());
            }
        }
        if self.amp
            && !providers
                .iter()
                .any(|known| known.eq_ignore_ascii_case(crate::posters::amp::PROVIDER))
        {
            providers.push(crate::posters::amp::PROVIDER.to_owned());
        }
        providers
    }

    pub(super) fn pools_current(&self) -> bool {
        self.pools_current
    }

    pub(super) fn remote(&self, key: u64) -> Option<&Remote> {
        self.remote.get(&key)
    }

    pub(super) fn blacklisted(&self, id: ItemId) -> &[Poster] {
        self.blacklisted
            .get(&id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub(super) fn owned_collections(&self) -> Vec<CollectionId> {
        let seasons = self
            .collections
            .iter()
            .flat_map(|collections| collections.values())
            .map(|recorded| recorded.id);
        let shelves = self
            .shelves
            .iter()
            .flat_map(|state| state.current.iter().chain(&state.incoming))
            .map(|shelf| shelf.id);
        let mut ids: Vec<CollectionId> = seasons.chain(shelves).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }
}

fn originals(state: &StateStore) -> Result<BTreeMap<ItemId, u64>, String> {
    let dir = state
        .path(ORIGINALS_DIR)
        .map_err(|error| describe(&error))?;
    let failed = |error: io::Error| format!("{}: {error}", dir.display());
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(failed(error)),
    };
    let mut found = BTreeMap::new();
    for entry in entries {
        let entry = entry.map_err(failed)?;
        let Some(id) = entry
            .file_name()
            .to_str()
            .filter(|name| name.len() == 32)
            .and_then(|name| ItemId::parse(name).ok())
        else {
            continue;
        };
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            found.insert(id, meta.len());
        }
    }
    Ok(found)
}

pub(super) fn key(url: &str) -> u64 {
    fnv(url.as_bytes())
}

pub(super) fn key_text(url: &str) -> String {
    format!("{:016x}", key(url))
}

pub(super) struct About {
    pub(super) name: String,
    pub(super) year: Option<i32>,
    pub(super) kind: ItemKind,
}

pub(super) struct Face {
    pub(super) overview: Option<String>,
    pub(super) tag: Option<String>,
}

pub(super) struct Catalogue {
    pub(super) client: Client,
    pub(super) titles: Vec<Title>,
    pub(super) about: Vec<About>,
    index: HashMap<ItemId, usize>,
    members: HashMap<CollectionId, Result<Vec<ItemSummary>, String>>,
    faces: HashMap<CollectionId, Face>,
}

impl Catalogue {
    async fn fetch(
        http: &Http,
        settings: &Settings,
        state: &StateStore,
        skip_tag: &str,
        collections: &[CollectionId],
    ) -> Result<Self, String> {
        let client = Client::connect(http.clone(), settings.clone(), Mode::DryRun, state)
            .await
            .map_err(|error| describe(&error))?;
        let (mut titles, mut about, mut index) = (Vec::new(), Vec::new(), HashMap::new());
        let mut scan = client
            .scan(&[ItemKind::Movie, ItemKind::Series])
            .fields(&[ItemField::Tags, ItemField::Lock]);
        while let Some(page) = scan.next_page().await.map_err(|error| describe(&error))? {
            for item in page {
                if index.contains_key(&item.id) {
                    continue;
                }
                index.insert(item.id, titles.len());
                about.push(About {
                    name: item.name.clone(),
                    year: item.year,
                    kind: item.kind,
                });
                titles.push(Title::new(item, skip_tag));
            }
        }
        drop(scan);
        let (mut members, mut faces) = (HashMap::new(), HashMap::new());
        for &id in collections {
            let listed = client
                .collection_members(id)
                .await
                .map_err(|error| describe(&error));
            members.insert(id, listed);
            match client.item(id.item_id()).await {
                Ok(Some(item)) => {
                    faces.insert(
                        id,
                        Face {
                            overview: item.overview.filter(|text| !text.trim().is_empty()),
                            tag: item.image_tags.get(&ImageType::Primary).cloned(),
                        },
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    debug!(error = %describe(&error), "the dashboard cannot read a collection")
                }
            }
        }
        Ok(Self {
            client,
            titles,
            about,
            index,
            members,
            faces,
        })
    }

    pub(super) fn get(&self, id: ItemId) -> Option<(&Title, &About)> {
        let at = *self.index.get(&id)?;
        Some((self.titles.get(at)?, self.about.get(at)?))
    }

    pub(super) fn contains(&self, id: ItemId) -> bool {
        self.index.contains_key(&id)
    }

    pub(super) fn face(&self, id: CollectionId) -> Option<&Face> {
        self.faces.get(&id)
    }

    pub(super) fn members(&self, id: CollectionId) -> Option<&[ItemSummary]> {
        self.members
            .get(&id)
            .and_then(|listed| listed.as_deref().ok())
    }
}

pub(super) struct Live {
    at: Instant,
    stamp: Stamp,
    pub(super) outcome: Result<Catalogue, String>,
}

impl Live {
    pub(super) async fn fetch(
        http: &Http,
        settings: &Settings,
        state: &StateStore,
        skip_tag: &str,
        snapshot: &Snapshot,
    ) -> Self {
        let collections = snapshot.owned_collections();
        let outcome = Catalogue::fetch(http, settings, state, skip_tag, &collections).await;
        match &outcome {
            Ok(catalogue) => debug!(
                titles = catalogue.titles.len(),
                "the dashboard read the library"
            ),
            Err(error) => debug!(%error, "the dashboard cannot reach Jellyfin"),
        }
        Self {
            at: Instant::now(),
            stamp: snapshot.stamp.clone(),
            outcome,
        }
    }

    pub(super) fn fresh_for(&self, stamp: &Stamp) -> bool {
        let lifetime = if self.outcome.is_ok() {
            LIVE_FOR
        } else {
            RETRY_AFTER
        };
        self.stamp == *stamp && self.at.elapsed() < lifetime
    }

    pub(super) fn catalogue(&self) -> Option<&Catalogue> {
        self.outcome.as_ref().ok()
    }
}
