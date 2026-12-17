use std::collections::HashSet;
use std::path::PathBuf;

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

    let swapped = async {
        client
            .download_remote_image(movie.id, ImageType::Primary, &candidate.url)
            .await?;
        let item = client.item(movie.id).await?.expect("movie still exists");
        let image = client.image(movie.id, ImageType::Primary).await?;
        Ok::<_, Error>((item.image_tags.get(&ImageType::Primary).cloned(), image))
    }
    .await;
    let restored = client
        .upload_image(movie.id, ImageType::Primary, &original)
        .await;
    let (swapped_tag, swapped_image) = swapped.expect("download a remote poster");
    restored.expect("restore the original poster");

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
