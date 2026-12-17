use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use vetrina::config::{BaseUrl, HttpConfig};
use vetrina::http::Http;
use vetrina::jellyfin::{Client, Error, Image, Mode, Refusal, Settings};
use vetrina::model::{CollectionId, ImageType, ItemId, ItemKind, LibraryItem};
use vetrina::secret::Secret;
use vetrina::state::StateStore;

struct Server {
    url: BaseUrl,
    api_key: Secret,
    libraries: Vec<String>,
}

fn server() -> Option<Server> {
    let url = std::env::var("VETRINA_E2E_JELLYFIN_URL").ok()?;
    let api_key = std::env::var("VETRINA_E2E_JELLYFIN_API_KEY").ok()?;
    let libraries = std::env::var("VETRINA_E2E_LIBRARIES")
        .unwrap_or_else(|_| "Movies,Shows".into())
        .split(',')
        .map(|name| name.trim().to_owned())
        .collect();
    Some(Server {
        url: BaseUrl::parse(&url).expect("VETRINA_E2E_JELLYFIN_URL"),
        api_key: Secret::new(api_key),
        libraries,
    })
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("vetrina-e2e-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).expect("scratch dir");
        Self(path)
    }

    fn state(&self) -> StateStore {
        StateStore::open(&self.0).expect("state store")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn connect(server: &Server, libraries: &[String], mode: Mode, scratch: &Scratch) -> Client {
    let settings = Settings {
        url: server.url.clone(),
        api_key: server.api_key.clone(),
        libraries: libraries.to_vec(),
        concurrency: 4,
        page_size: 2,
    };
    let http = Http::new(&HttpConfig::default()).expect("http client");
    Client::connect(http, settings, mode, &scratch.state())
        .await
        .expect("connect to the test server")
}

async fn scan_all(client: &Client) -> Vec<LibraryItem> {
    let mut scan = client.scan(&[ItemKind::Movie, ItemKind::Series]);
    let mut items = Vec::new();
    while let Some(item) = scan.next().await.expect("scan page") {
        items.push(item);
    }
    items
}

macro_rules! require_server {
    () => {
        match server() {
            Some(server) => server,
            None => {
                eprintln!("VETRINA_E2E_JELLYFIN_URL is not set; skipping");
                return;
            }
        }
    };
}

#[tokio::test]
async fn system_info_and_libraries() {
    let server = require_server!();
    let scratch = Scratch::new("info");
    let client = connect(&server, &server.libraries, Mode::DryRun, &scratch).await;
    assert_eq!(client.server().major_version(), Some(12));
    assert_eq!(
        client.system_info().await.expect("system info").id,
        client.server().id
    );
    let folders = client.virtual_folders().await.expect("virtual folders");
    for name in &server.libraries {
        assert!(folders.iter().any(|folder| &folder.name == name), "{name}");
    }
    assert_eq!(client.libraries().len(), server.libraries.len());
}

#[tokio::test]
async fn paging_stays_inside_the_allow_list() {
    let server = require_server!();
    let scratch = Scratch::new("paging");
    let client = connect(&server, &server.libraries, Mode::DryRun, &scratch).await;
    let items = scan_all(&client).await;
    let mut expected = 0;
    for library in client.libraries() {
        expected += client
            .count(library, &[ItemKind::Movie, ItemKind::Series])
            .await
            .expect("count");
    }
    assert_eq!(items.len(), usize::try_from(expected).expect("count fits"));
    assert!(
        items.len() > 2,
        "the test library should span several pages"
    );
    let ids: HashSet<ItemId> = items.iter().map(|item| item.id).collect();
    assert_eq!(ids.len(), items.len());
    assert!(
        items
            .iter()
            .all(|item| server.libraries.iter().any(|name| **name == *item.library))
    );

    let others: Vec<String> = client
        .virtual_folders()
        .await
        .expect("virtual folders")
        .into_iter()
        .map(|folder| folder.name)
        .filter(|name| !server.libraries.contains(name) && name != "Collections")
        .collect();
    if others.is_empty() {
        return;
    }
    let outside_client = connect(&server, &others, Mode::DryRun, &scratch).await;
    let outside = scan_all(&outside_client).await;
    assert!(outside.iter().all(|item| !ids.contains(&item.id)));
    if let Some(stranger) = outside.first() {
        assert!(
            client
                .library_item(stranger.id)
                .await
                .expect("lookup")
                .is_none()
        );
        let refused = client
            .download_remote_image(stranger.id, ImageType::Primary, "https://example.org/x.jpg")
            .await;
        assert!(matches!(
            refused,
            Err(Error::Refused(Refusal::OutOfScope { .. }))
        ));
    }
}

#[tokio::test]
async fn remote_images_for_one_movie() {
    let server = require_server!();
    let scratch = Scratch::new("remote");
    let client = connect(&server, &server.libraries, Mode::DryRun, &scratch).await;
    let movie = scan_all(&client)
        .await
        .into_iter()
        .find(|item| item.kind == ItemKind::Movie && item.provider_ids.tmdb.is_some())
        .expect("a movie with a TMDB id");
    let images = client
        .remote_images(movie.id, ImageType::Primary)
        .await
        .expect("remote images");
    assert!(
        !images.is_empty(),
        "no remote posters for {}",
        movie.label()
    );
    assert!(images.iter().all(|image| image.url.starts_with("http")));
}

#[tokio::test]
async fn collection_round_trip() {
    let server = require_server!();
    let scratch = Scratch::new("collection");
    let client = connect(&server, &server.libraries, Mode::Live, &scratch).await;
    let movies: Vec<ItemId> = scan_all(&client)
        .await
        .into_iter()
        .filter(|item| item.kind == ItemKind::Movie)
        .map(|item| item.id)
        .take(2)
        .collect();
    assert_eq!(movies.len(), 2);
    let name = format!("vetrina-test-foundation-{}", std::process::id());
    let id = client
        .create_collection(&name, &movies[..1])
        .await
        .expect("create");

    let outcome = exercise_collection(&client, id, &movies).await;
    let deleted = client.delete_collection(id).await;
    outcome.expect("collection steps");
    deleted.expect("delete");
    assert!(client.item(id.item_id()).await.expect("lookup").is_none());
    assert!(
        !Raw::new(&server).folder_exists(&name).await,
        "the collection's folder outlived the delete"
    );
    assert!(
        client
            .collections()
            .await
            .expect("collections")
            .iter()
            .all(|collection| collection.id != id)
    );
}

async fn exercise_collection(
    client: &Client,
    id: CollectionId,
    movies: &[ItemId],
) -> Result<(), String> {
    let members = |list: Vec<vetrina::jellyfin::ItemSummary>| -> HashSet<ItemId> {
        list.into_iter().map(|member| member.id).collect()
    };
    let initial = members(
        client
            .collection_members(id)
            .await
            .map_err(|e| e.to_string())?,
    );
    if initial != HashSet::from([movies[0]]) {
        return Err(format!("unexpected initial members {initial:?}"));
    }
    let mut scan = client.scan(&[ItemKind::Movie]);
    let mut scanned = Vec::new();
    while let Some(item) = scan.next().await.map_err(|e| e.to_string())? {
        scanned.push(item);
    }
    if let Some(other) = scanned.iter().find(|item| item.kind != ItemKind::Movie) {
        return Err(format!(
            "a movie scan yielded the {} {}",
            other.kind, other.name
        ));
    }
    if !scanned.iter().any(|item| item.id == movies[0]) {
        return Err("a movie inside a collection is missing from the scan".into());
    }
    let mut counted = 0;
    for library in client.libraries() {
        counted += client
            .count(library, &[ItemKind::Movie])
            .await
            .map_err(|e| e.to_string())?;
    }
    if usize::try_from(counted).ok() != Some(scanned.len()) {
        return Err(format!(
            "count reports {counted} movies but the scan found {}",
            scanned.len()
        ));
    }
    client
        .add_to_collection(id, &movies[1..])
        .await
        .map_err(|e| e.to_string())?;
    let added = members(
        client
            .collection_members(id)
            .await
            .map_err(|e| e.to_string())?,
    );
    if added != HashSet::from([movies[0], movies[1]]) {
        return Err(format!("unexpected members after add {added:?}"));
    }
    client
        .remove_from_collection(id, &movies[..1])
        .await
        .map_err(|e| e.to_string())?;
    let removed = members(
        client
            .collection_members(id)
            .await
            .map_err(|e| e.to_string())?,
    );
    if removed != HashSet::from([movies[1]]) {
        return Err(format!("unexpected members after remove {removed:?}"));
    }
    let listed = client.collections().await.map_err(|e| e.to_string())?;
    if !listed
        .iter()
        .any(|collection| collection.id == id && collection.owned)
    {
        return Err("the new collection is not listed as owned".into());
    }
    match client.delete_collection(CollectionId::new(movies[0])).await {
        Err(Error::Refused(Refusal::NotACollection { .. })) => Ok(()),
        other => Err(format!("deleting a movie was not refused: {other:?}")),
    }
}

const CLOCK_RESOLUTION: Duration = Duration::from_millis(1100);
const SAVE_SETTLE: Duration = Duration::from_secs(3);

#[tokio::test]
async fn hand_recreated_collection_is_not_owned() {
    let server = require_server!();
    let scratch = Scratch::new("recreated");
    let client = connect(&server, &server.libraries, Mode::Live, &scratch).await;
    let movies: Vec<ItemId> = scan_all(&client)
        .await
        .into_iter()
        .filter(|item| item.kind == ItemKind::Movie)
        .map(|item| item.id)
        .take(2)
        .collect();
    let (movie, other) = (movies[0], movies[1]);
    let name = format!("vetrina-test-foundation-recreated-{}", std::process::id());
    let ours = client
        .create_collection(&name, &[movie])
        .await
        .expect("create");
    assert!(client.owns(ours).await.expect("owns"));

    let raw = Raw::new(&server);
    raw.delete(ours.item_id(), &client).await;
    tokio::time::sleep(CLOCK_RESOLUTION).await;
    let theirs = raw.create(&name, movie).await;
    let outcome = refuses_everything(&client, theirs, movie).await;
    raw.delete(theirs, &client).await;
    assert_eq!(theirs, ours.item_id(), "Jellyfin reused the id");
    outcome.expect("vetrina left the hand-made collection alone");

    let picks = format!("vetrina-test-foundation-hijack-{}", std::process::id());
    let person = raw.create(&format!("{picks}: Picks"), movie).await;
    let hijack = client
        .create_collection(&format!("{picks}? Picks"), &[other])
        .await;
    let kept = client
        .item(person)
        .await
        .expect("lookup")
        .map(|item| item.name);
    let members: Vec<ItemId> = client
        .collection_members(CollectionId::new(person))
        .await
        .expect("members")
        .into_iter()
        .map(|member| member.id)
        .collect();
    raw.delete(person, &client).await;
    assert!(
        matches!(hijack, Err(Error::Refused(Refusal::NameTaken { .. }))),
        "{hijack:?}"
    );
    assert_eq!(kept, Some(format!("{picks}: Picks")));
    assert_eq!(members, [movie]);
}

async fn refuses_everything(client: &Client, id: ItemId, movie: ItemId) -> Result<(), String> {
    let collection = CollectionId::new(id);
    let not_owned = |outcome: Result<(), Error>, what: &str| match outcome {
        Err(Error::Refused(Refusal::NotOwned { .. })) => Ok(()),
        other => Err(format!("{what} was not refused: {other:?}")),
    };
    if client.owns(collection).await.map_err(|e| e.to_string())? {
        return Err("owns() claims the hand-made collection".into());
    }
    let listed = client.collections().await.map_err(|e| e.to_string())?;
    if listed
        .iter()
        .any(|entry| entry.id == collection && entry.owned)
    {
        return Err("collections() lists the hand-made collection as owned".into());
    }
    not_owned(client.add_to_collection(collection, &[movie]).await, "add")?;
    not_owned(
        client.remove_from_collection(collection, &[movie]).await,
        "remove",
    )?;
    not_owned(client.delete_collection(collection).await, "delete")?;
    match client.item(id).await.map_err(|e| e.to_string())? {
        Some(item) if item.kind == ItemKind::BoxSet => Ok(()),
        other => Err(format!("the hand-made collection is gone: {other:?}")),
    }
}

struct Raw {
    http: Http,
    url: BaseUrl,
    auth: String,
}

impl Raw {
    fn new(server: &Server) -> Self {
        Self {
            http: Http::new(&HttpConfig::default()).expect("http client"),
            url: server.url.clone(),
            auth: format!("MediaBrowser Token=\"{}\"", server.api_key.expose()),
        }
    }

    async fn create(&self, name: &str, member: ItemId) -> ItemId {
        let url = reqwest::Url::parse_with_params(
            &self.url.join("/Collections"),
            [("name", name.to_owned()), ("ids", member.to_string())],
        )
        .expect("url");
        let request = self
            .http
            .client()
            .post(url)
            .header("Authorization", &self.auth);
        let fetched = self.http.fetch(request).await.expect("create by hand");
        assert!(fetched.status.is_success(), "{}", fetched.status);
        let created: serde_json::Value = serde_json::from_slice(&fetched.body).expect("json");
        ItemId::parse(created["Id"].as_str().expect("Id")).expect("id")
    }

    async fn folder_exists(&self, name: &str) -> bool {
        let url = reqwest::Url::parse_with_params(
            &self.url.join("/Environment/DirectoryContents"),
            [
                ("path", "/config/data/collections"),
                ("includeDirectories", "true"),
            ],
        )
        .expect("url");
        let request = self
            .http
            .client()
            .get(url)
            .header("Authorization", &self.auth);
        let fetched = self.http.fetch(request).await.expect("list folders");
        assert!(fetched.status.is_success(), "{}", fetched.status);
        let entries: Vec<serde_json::Value> = serde_json::from_slice(&fetched.body).expect("json");
        let folder = format!("{name} [boxset]");
        entries.iter().any(|entry| entry["Name"] == folder.as_str())
    }

    async fn delete(&self, id: ItemId, client: &Client) {
        tokio::time::sleep(SAVE_SETTLE).await;
        for _ in 0..5 {
            let request = self
                .http
                .client()
                .delete(self.url.join(&format!("/Items/{id}")))
                .header("Authorization", &self.auth);
            let fetched = self.http.fetch(request).await.expect("delete by hand");
            assert!(fetched.status.is_success(), "{}", fetched.status);
            tokio::time::sleep(Duration::from_secs(1)).await;
            if client.item(id).await.expect("lookup").is_none() {
                return;
            }
        }
        panic!("{id} survived five deletes");
    }
}

const WEBP: &[u8] = &[
    0x52, 0x49, 0x46, 0x46, 0x22, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38, 0x4c,
    0x16, 0x00, 0x00, 0x00, 0x2f, 0x03, 0x40, 0x01, 0x00, 0x07, 0xd0, 0xb2, 0xca, 0x34, 0xb3, 0xff,
    0x01, 0x80, 0x20, 0xfc, 0x6f, 0x9b, 0x88, 0xe8, 0x7f, 0x08,
];

#[tokio::test]
async fn image_download_then_restore() {
    let server = require_server!();
    let scratch = Scratch::new("image");
    let client = connect(&server, &server.libraries, Mode::Live, &scratch).await;
    let movie = scan_all(&client)
        .await
        .into_iter()
        .rev()
        .find(|item| {
            item.kind == ItemKind::Movie
                && item.provider_ids.tmdb.is_some()
                && item.image_tag(ImageType::Primary).is_some()
        })
        .expect("a movie with a poster");
    let original: Image = client
        .image(movie.id, ImageType::Primary)
        .await
        .expect("fetch poster")
        .expect("poster exists");
    let original_tag = movie.image_tag(ImageType::Primary).map(str::to_owned);
    let candidate = client
        .remote_images(movie.id, ImageType::Primary)
        .await
        .expect("remote images")
        .into_iter()
        .next()
        .expect("a remote poster");

    let webp = Image {
        content_type: "image/webp".into(),
        bytes: WEBP.to_vec().into(),
    };
    let swapped = async {
        client
            .upload_image(movie.id, ImageType::Primary, &webp)
            .await?;
        let stored = client.image(movie.id, ImageType::Primary).await?;
        client
            .download_remote_image(movie.id, ImageType::Primary, &candidate.url)
            .await?;
        let item = client.item(movie.id).await?.expect("movie still exists");
        let image = client.image(movie.id, ImageType::Primary).await?;
        Ok::<_, Error>((
            stored,
            item.image_tags.get(&ImageType::Primary).cloned(),
            image,
        ))
    }
    .await;
    let restored = client
        .upload_image(movie.id, ImageType::Primary, &original)
        .await;
    let (stored, swapped_tag, swapped_image) = swapped.expect("swap the poster");
    restored.expect("restore the original poster");

    assert_eq!(stored, Some(webp), "the stored WebP came back altered");
    assert_ne!(swapped_tag, original_tag);
    assert_ne!(
        swapped_image.map(|image| image.bytes),
        Some(original.bytes.clone())
    );
    let after = client
        .image(movie.id, ImageType::Primary)
        .await
        .expect("fetch restored poster")
        .expect("restored poster exists");
    assert_eq!(after.bytes, original.bytes);
}
