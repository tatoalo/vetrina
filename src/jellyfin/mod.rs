mod collections;
mod error;
mod images;
mod items;
mod scan;
#[cfg(test)]
mod tests;
mod types;

use std::collections::BTreeMap;
use std::fmt::{self, Display};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use jiff::Timestamp;
use reqwest::Method;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::{OnceCell, Semaphore};
use tracing::{debug, info, warn};

use crate::config::{BaseUrl, JellyfinConfig};
use crate::http::{Fetched, Http, Retry};
use crate::model::{CollectionId, ItemId, ItemKind};
use crate::secret::Secret;
use crate::state::{StateError, StateStore, write_atomic};

pub use collections::Collection;
pub use error::{Error, Refusal};
pub use images::Image;
pub use items::{ItemField, Page};
pub use scan::Scan;
pub use types::{Item, ItemSummary, RemoteImage, SystemInfo, VirtualFolder};

pub const SUPPORTED_MAJOR_VERSION: u32 = 12;
const OWNED_COLLECTIONS_FILE: &str = ".owned-collections.json";
const LOOKUP_BATCH: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Live,
    DryRun,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub url: BaseUrl,
    pub api_key: Secret,
    pub libraries: Vec<String>,
    pub concurrency: usize,
    pub page_size: u32,
}

impl Settings {
    pub fn new(config: &JellyfinConfig, api_key: Secret) -> Self {
        Self {
            url: config.url.clone(),
            api_key,
            libraries: config.libraries.clone(),
            concurrency: config.concurrency,
            page_size: config.page_size,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Library {
    id: ItemId,
    name: Arc<str>,
    collection_type: Option<String>,
}

impl Library {
    pub fn id(&self) -> ItemId {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn collection_type(&self) -> Option<&str> {
        self.collection_type.as_deref()
    }

    fn shared_name(&self) -> Arc<str> {
        Arc::clone(&self.name)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Query(Vec<(&'static str, String)>);

impl Query {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, key: &'static str, value: impl Display) -> Self {
        self.0.push((key, value.to_string()));
        self
    }

    pub fn list<I>(mut self, key: &'static str, values: I) -> Self
    where
        I: IntoIterator,
        I::Item: Display,
    {
        let mut joined = String::new();
        for value in values {
            if !joined.is_empty() {
                joined.push(',');
            }
            joined.push_str(&value.to_string());
        }
        if !joined.is_empty() {
            self.0.push((key, joined));
        }
        self
    }
}

#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    transport: Transport,
    mode: Mode,
    page_size: u32,
    server: SystemInfo,
    libraries: Vec<Library>,
    locations: Vec<Location>,
    owned: Owned,
    placeholders: AtomicU32,
    user: OnceCell<ItemId>,
}

#[derive(Debug)]
struct Location {
    root: String,
    library: Option<usize>,
}

struct Transport {
    http: Http,
    base: BaseUrl,
    auth: HeaderValue,
    permits: Semaphore,
}

struct Upload {
    content_type: String,
    bytes: Bytes,
}

struct Mutation {
    method: Method,
    path: String,
    query: Query,
    body: Option<Upload>,
    retry: Retry,
}

impl Mutation {
    fn post(path: impl Into<String>, query: Query) -> Self {
        Self {
            method: Method::POST,
            path: path.into(),
            query,
            body: None,
            retry: Retry::Idempotent,
        }
    }

    fn delete(path: impl Into<String>, query: Query) -> Self {
        Self {
            method: Method::DELETE,
            ..Self::post(path, query)
        }
    }

    fn body(mut self, upload: Upload) -> Self {
        self.body = Some(upload);
        self
    }

    fn retry(mut self, retry: Retry) -> Self {
        self.retry = retry;
        self
    }
}

impl Client {
    pub async fn connect(
        http: Http,
        settings: Settings,
        mode: Mode,
        state: &StateStore,
    ) -> Result<Self, Error> {
        let mut auth = HeaderValue::from_str(&format!(
            "MediaBrowser Token=\"{}\"",
            settings.api_key.expose()
        ))
        .map_err(|_| Error::Unsupported("the API key cannot be sent in a header"))?;
        auth.set_sensitive(true);
        let transport = Transport {
            http,
            base: settings.url,
            auth,
            permits: Semaphore::new(settings.concurrency.max(1)),
        };
        let server: SystemInfo = transport.get_json("/System/Info", Query::new()).await?;
        match server.major_version() {
            Some(SUPPORTED_MAJOR_VERSION) => {}
            _ => warn!(
                version = %server.version,
                "vetrina targets Jellyfin {SUPPORTED_MAJOR_VERSION}; other versions are untested"
            ),
        }
        let folders: Vec<VirtualFolder> = transport
            .get_json("/Library/VirtualFolders", Query::new())
            .await?;
        let (libraries, locations) = resolve_libraries(&folders, &settings.libraries)?;
        let owned = Owned::load(state.reserved_path(OWNED_COLLECTIONS_FILE))?;
        Ok(Self {
            inner: Arc::new(Inner {
                transport,
                mode,
                page_size: settings.page_size.max(1),
                server,
                libraries,
                locations,
                owned,
                placeholders: AtomicU32::new(0),
                user: OnceCell::new(),
            }),
        })
    }

    pub fn mode(&self) -> Mode {
        self.inner.mode
    }

    pub fn is_dry_run(&self) -> bool {
        self.inner.mode == Mode::DryRun
    }

    pub fn server(&self) -> &SystemInfo {
        &self.inner.server
    }

    pub fn libraries(&self) -> &[Library] {
        &self.inner.libraries
    }

    pub fn library(&self, name: &str) -> Option<&Library> {
        self.inner.libraries.iter().find(|lib| &*lib.name == name)
    }

    pub fn page_size(&self) -> u32 {
        self.inner.page_size
    }

    pub async fn system_info(&self) -> Result<SystemInfo, Error> {
        self.get_json("/System/Info", Query::new()).await
    }

    pub async fn virtual_folders(&self) -> Result<Vec<VirtualFolder>, Error> {
        self.get_json("/Library/VirtualFolders", Query::new()).await
    }

    pub fn library_for_path(&self, path: &str) -> Option<&Library> {
        self.inner
            .locations
            .iter()
            .filter(|location| within(path, &location.root))
            .max_by_key(|location| location.root.len())
            .and_then(|location| location.library)
            .and_then(|index| self.inner.libraries.get(index))
    }

    pub async fn library_of(&self, id: ItemId) -> Result<Option<&Library>, Error> {
        Ok(self
            .item(id)
            .await?
            .and_then(|item| self.library_of_item(&item)))
    }

    fn library_of_item(&self, item: &Item) -> Option<&Library> {
        item.path
            .as_deref()
            .and_then(|path| self.library_for_path(path))
    }

    pub(crate) async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        query: Query,
    ) -> Result<T, Error> {
        self.inner.transport.get_json(path, query).await
    }

    pub(crate) async fn get_bytes(&self, path: &str, query: Query) -> Result<Fetched, Error> {
        self.inner
            .transport
            .send(Method::GET, path, &query, None, Retry::Idempotent)
            .await
    }

    pub async fn owns(&self, id: CollectionId) -> Result<bool, Error> {
        if !self.inner.owned.knows(id.item_id()) {
            return Ok(false);
        }
        Ok(self
            .item(id.item_id())
            .await?
            .is_some_and(|item| self.owns_item(&item)))
    }

    fn owns_item(&self, item: &Item) -> bool {
        item.kind == ItemKind::BoxSet && self.inner.owned.matches(item.id, item.date_created)
    }

    async fn ensure_owned(&self, id: CollectionId) -> Result<(), Error> {
        if self.is_dry_run() && id.is_placeholder() {
            return Ok(());
        }
        let item_id = id.item_id();
        match self.item(item_id).await? {
            Some(item) if self.owns_item(&item) => Ok(()),
            Some(item) if item.kind == ItemKind::BoxSet => Err(Refusal::NotOwned {
                id: item_id,
                name: item.name,
            }
            .into()),
            Some(item) => Err(Refusal::NotACollection {
                id: item_id,
                kind: item.kind,
            }
            .into()),
            None => Err(Refusal::Missing { id: item_id }.into()),
        }
    }

    async fn ensure_writable(&self, ids: &[ItemId]) -> Result<(), Error> {
        let pending: Vec<ItemId> = ids
            .iter()
            .copied()
            .filter(|id| !(self.is_dry_run() && id.is_placeholder()))
            .collect();
        for batch in pending.chunks(LOOKUP_BATCH) {
            let found = self.lookup(batch, &[]).await?;
            for id in batch {
                let inside = found
                    .iter()
                    .find(|item| item.id == *id)
                    .is_some_and(|item| {
                        self.library_of_item(item).is_some() || self.owns_item(item)
                    });
                if !inside {
                    return Err(Refusal::OutOfScope { id: *id }.into());
                }
            }
        }
        Ok(())
    }

    async fn user(&self) -> Result<ItemId, Error> {
        self.inner
            .user
            .get_or_try_init(|| async {
                let users: Vec<types::User> = self.get_json("/Users", Query::new()).await?;
                users
                    .iter()
                    .find(|user| user.is_administrator())
                    .or(users.first())
                    .map(|user| user.id)
                    .ok_or(Error::Unsupported("the server has no users"))
            })
            .await
            .copied()
    }

    fn next_placeholder(&self) -> ItemId {
        ItemId::placeholder(self.inner.placeholders.fetch_add(1, Ordering::Relaxed) + 1)
    }

    async fn mutate(&self, intent: String, mutation: Mutation) -> Result<Option<Fetched>, Error> {
        if self.is_dry_run() {
            info!(dry_run = true, "would {intent}");
            return Ok(None);
        }
        debug!("{intent}");
        let Mutation {
            method,
            path,
            query,
            body,
            retry,
        } = mutation;
        self.inner
            .transport
            .send(method, &path, &query, body, retry)
            .await
            .map(Some)
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.inner.transport.base)
            .field("mode", &self.inner.mode)
            .field("libraries", &self.inner.libraries)
            .finish_non_exhaustive()
    }
}

impl Transport {
    async fn get_json<T: DeserializeOwned>(&self, path: &str, query: Query) -> Result<T, Error> {
        let fetched = self
            .send(Method::GET, path, &query, None, Retry::Idempotent)
            .await?;
        decode(path, &fetched.body)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        query: &Query,
        body: Option<Upload>,
        retry: Retry,
    ) -> Result<Fetched, Error> {
        let mut url = reqwest::Url::parse(&self.base.join(path))
            .map_err(|_| Error::Unsupported("the request path is not a valid URL"))?;
        if !query.0.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(query.0.iter().map(|(key, value)| (*key, value.as_str())));
        }
        let mut request = self
            .http
            .client()
            .request(method.clone(), url)
            .header(AUTHORIZATION, self.auth.clone());
        if let Some(upload) = body {
            request = request
                .header(CONTENT_TYPE, upload.content_type)
                .body(upload.bytes);
        }
        let _permit = self.permits.acquire().await.ok();
        let fetched = self
            .http
            .fetch_with(request, retry)
            .await
            .map_err(|source| Error::Transport {
                method: method.clone(),
                path: path.to_owned(),
                source,
            })?;
        if fetched.status.is_success() {
            Ok(fetched)
        } else {
            Err(Error::Status {
                method,
                path: path.to_owned(),
                status: fetched.status,
                detail: problem_detail(&fetched.body),
            })
        }
    }
}

fn decode<T: DeserializeOwned>(path: &str, body: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(body).map_err(|source| Error::Decode {
        path: path.to_owned(),
        source,
    })
}

fn problem_detail(body: &[u8]) -> String {
    #[derive(Deserialize)]
    struct Problem {
        title: Option<String>,
        detail: Option<String>,
    }
    let text = match serde_json::from_slice::<Problem>(body) {
        Ok(problem) => problem.detail.or(problem.title).unwrap_or_default(),
        Err(_) => String::from_utf8_lossy(body).trim().to_owned(),
    };
    if text.is_empty() {
        String::new()
    } else {
        format!(": {}", text.chars().take(200).collect::<String>())
    }
}

fn resolve_libraries(
    folders: &[VirtualFolder],
    names: &[String],
) -> Result<(Vec<Library>, Vec<Location>), Error> {
    let mut libraries = Vec::with_capacity(names.len());
    let mut missing = Vec::new();
    for name in names {
        match folders
            .iter()
            .find(|folder| folder.name == *name)
            .and_then(|folder| Some((folder, folder.item_id?)))
        {
            Some((folder, id)) => libraries.push(Library {
                id,
                name: Arc::from(name.as_str()),
                collection_type: folder.collection_type.clone(),
            }),
            None => missing.push(name.clone()),
        }
    }
    if !missing.is_empty() {
        return Err(Error::MissingLibraries(missing));
    }
    let locations = folders
        .iter()
        .flat_map(|folder| {
            let library = libraries.iter().position(|lib| *lib.name == folder.name);
            folder.locations.iter().map(move |root| Location {
                root: root.clone(),
                library,
            })
        })
        .collect();
    Ok((libraries, locations))
}

fn within(path: &str, root: &str) -> bool {
    let root = root.trim_end_matches(['/', '\\']);
    !root.is_empty()
        && path
            .strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '\\']))
}

struct Owned {
    path: PathBuf,
    created: Mutex<BTreeMap<ItemId, Timestamp>>,
}

#[derive(Deserialize, Serialize)]
struct OwnedEntry {
    id: ItemId,
    created: Timestamp,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredEntry {
    Current(OwnedEntry),
    Legacy(ItemId),
}

#[derive(Default, Deserialize)]
struct OwnedFile {
    collections: Vec<StoredEntry>,
}

#[derive(Serialize)]
struct OwnedFileRef {
    collections: Vec<OwnedEntry>,
}

impl Owned {
    fn load(path: PathBuf) -> Result<Self, StateError> {
        let stored = match std::fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice::<OwnedFile>(&bytes)
                    .map_err(|source| StateError::Json {
                        path: path.clone(),
                        source,
                    })?
                    .collections
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(source) => return Err(StateError::Io { path, source }),
        };
        let mut created = BTreeMap::new();
        let mut legacy = Vec::new();
        for entry in stored {
            match entry {
                StoredEntry::Current(entry) => {
                    created.insert(entry.id, entry.created);
                }
                StoredEntry::Legacy(id) => legacy.push(id.to_string()),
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
            created: Mutex::new(created),
        })
    }

    fn knows(&self, id: ItemId) -> bool {
        self.created
            .lock()
            .is_ok_and(|created| created.contains_key(&id))
    }

    fn matches(&self, id: ItemId, created: Option<Timestamp>) -> bool {
        let Some(created) = created else {
            return false;
        };
        self.created.lock().is_ok_and(|recorded| {
            recorded
                .get(&id)
                .is_some_and(|recorded| recorded.as_second() == created.as_second())
        })
    }

    fn insert(&self, id: ItemId, at: Timestamp) -> Result<(), StateError> {
        let mut created = self.created.lock().unwrap_or_else(PoisonError::into_inner);
        if created.insert(id, at) != Some(at) {
            self.persist(&created)?;
        }
        Ok(())
    }

    fn remove(&self, id: ItemId) -> Result<(), StateError> {
        let mut created = self.created.lock().unwrap_or_else(PoisonError::into_inner);
        if created.remove(&id).is_some() {
            self.persist(&created)?;
        }
        Ok(())
    }

    fn persist(&self, created: &BTreeMap<ItemId, Timestamp>) -> Result<(), StateError> {
        let file = OwnedFileRef {
            collections: created
                .iter()
                .map(|(id, created)| OwnedEntry {
                    id: *id,
                    created: *created,
                })
                .collect(),
        };
        let bytes = serde_json::to_vec_pretty(&file).map_err(|source| StateError::Json {
            path: self.path.clone(),
            source,
        })?;
        write_atomic(&self.path, &bytes)
    }
}
