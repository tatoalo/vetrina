use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;
use vetrina::app::App;
use vetrina::config::{BaseUrl, Config, HttpConfig};
use vetrina::http::Http;
use vetrina::jellyfin::{Client, Mode, Settings};
use vetrina::job::Cancel;
use vetrina::model::{CollectionId, ItemId, ItemKind, LibraryItem};
use vetrina::report::Report;
use vetrina::secret::{Secret, Secrets};
use vetrina::state::StateStore;

const BAD_MDBLIST_KEY: &str = "vetrina-test-seasons-invalid-key";

struct Server {
    url: String,
    api_key: Secret,
    mdblist: Option<String>,
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Server {
    fn from_env() -> Option<Self> {
        Some(Self {
            url: std::env::var("VETRINA_E2E_JELLYFIN_URL").ok()?,
            api_key: Secret::new(std::env::var("VETRINA_E2E_JELLYFIN_API_KEY").ok()?),
            mdblist: std::env::var("VETRINA_E2E_MDBLIST_API_KEY")
                .ok()
                .filter(|key| !key.trim().is_empty()),
        })
    }

    fn config(&self, state: &Path, season: &str) -> Config {
        let text = format!(
            "timezone = \"Europe/Rome\"\nstate_dir = \"{}\"\n[jellyfin]\nurl = \"{}\"\nlibraries = [\"Movies\", \"Shows\"]\n[seasons]\nenabled = true\n[[seasons.season]]\nkey = \"e2e\"\n{season}",
            state.display(),
            self.url
        );
        Config::from_toml(&text, Path::new("e2e.toml")).expect("config")
    }

    async fn run(&self, config: &Config, mdblist: Option<&str>, dry_run: bool) -> Report {
        let secrets = Secrets::new(mdblist.map(Secret::new), None);
        let app = App::new(config.clone(), self.api_key.clone(), secrets).expect("app");
        let job = app.job("seasons").expect("seasons job");
        app.execute(job, dry_run, &Cancel::default()).await
    }

    async fn client(&self, state: &Path, mode: Mode) -> Client {
        let settings = Settings {
            url: BaseUrl::parse(&self.url).expect("url"),
            api_key: self.api_key.clone(),
            libraries: vec!["Movies".into(), "Shows".into()],
            concurrency: 4,
            page_size: 200,
        };
        let http = Http::new(&HttpConfig::default()).expect("http");
        let state = StateStore::open(state).expect("state");
        Client::connect(http, settings, mode, &state)
            .await
            .expect("connect")
    }
}

fn ensure(ok: bool, what: impl FnOnce() -> String) -> Result<(), String> {
    if ok { Ok(()) } else { Err(what()) }
}

fn actions(report: &Report) -> Vec<&'static str> {
    report.changes.iter().map(|change| change.action).collect()
}

async fn find(client: &Client, name: &str) -> Result<Option<CollectionId>, String> {
    let all = client.collections().await.map_err(|e| e.to_string())?;
    Ok(all.into_iter().find(|c| c.name == name).map(|c| c.id))
}

async fn members(client: &Client, id: CollectionId) -> Result<BTreeSet<ItemId>, String> {
    let list = client
        .collection_members(id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(list.into_iter().map(|member| member.id).collect())
}

fn listed(list: Option<&Value>, item: &LibraryItem) -> bool {
    let Some(list) = list else {
        return false;
    };
    let has = |field: &str, value: Value| {
        list[field]
            .as_array()
            .is_some_and(|values| values.contains(&value))
    };
    let tmdb = match item.kind {
        ItemKind::Movie => "tmdb_movies",
        _ => "tmdb_shows",
    };
    item.provider_ids
        .imdb
        .as_ref()
        .is_some_and(|imdb| has("imdb", Value::from(imdb.to_ascii_lowercase())))
        || item
            .provider_ids
            .tmdb
            .is_some_and(|id| has(tmdb, Value::from(id)))
}

async fn catalog(server: &Server, client: &Client) -> Vec<LibraryItem> {
    let http = Http::new(&HttpConfig::default()).expect("http");
    let auth = format!("MediaBrowser Token=\"{}\"", server.api_key.expose());
    let mut ids = Vec::new();
    for library in client.libraries() {
        let url = format!(
            "{}/Items?parentId={}&recursive=true&includeItemTypes=Movie,Series&collapseBoxSetItems=false",
            server.url.trim_end_matches('/'),
            library.id()
        );
        let request = http.client().get(url).header("Authorization", &auth);
        let fetched = http.fetch(request).await.expect("list the library");
        let body: Value = serde_json::from_slice(&fetched.body).expect("items");
        ids.extend(
            body["Items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| item["Id"].as_str())
                .map(|id| ItemId::parse(id).expect("item id")),
        );
    }
    client.library_items(&ids).await.expect("library items")
}

async fn expected(server: &Server, client: &Client, list: Option<&Value>) -> BTreeSet<ItemId> {
    let mut wanted = BTreeSet::new();
    for item in catalog(server, client).await {
        let tagged = item
            .tags
            .iter()
            .any(|tag| tag.eq_ignore_ascii_case("christmas"));
        let included = item.name == "The Shining" && item.year == Some(1980);
        let excluded = item.name == "Die Hard";
        if !excluded && (tagged || included || listed(list, &item)) {
            wanted.insert(item.id);
        }
    }
    wanted
}

fn season(name: &str, window: bool, exclude: &[&str], list: bool) -> String {
    let mut text = format!(
        "name = \"{name}\"\ntags = [\"Christmas\"]\ninclude = [\"the shining (1980)\"]\nexclude = {exclude:?}\n"
    );
    if window {
        text.push_str("window = \"01-01..12-31\"\n");
    }
    if list {
        text.push_str("lists = [8113]\n");
    }
    text
}

async fn lifecycle(server: &Server, dir: &Path, name: &str) -> Result<(), String> {
    let mdblist = server.mdblist.as_deref();
    let open = server.config(dir, &season(name, true, &["Die Hard"], mdblist.is_some()));
    let inspect = server.client(dir, Mode::DryRun).await;

    let dry = server.run(&open, mdblist, true).await;
    ensure(dry.is_ok() && actions(&dry) == ["create"], || {
        format!("dry run: {dry}")
    })?;
    ensure(find(&inspect, name).await?.is_none(), || {
        "the dry run created a collection".into()
    })?;

    let live = server.run(&open, mdblist, false).await;
    ensure(live.is_ok() && actions(&live) == ["create"], || {
        format!("live run: {live}")
    })?;
    let id = find(&inspect, name)
        .await?
        .ok_or("the collection was not created")?;
    let state = StateStore::open(dir).expect("state");
    let cached: Option<Value> = state.load_opt("seasons/lists.json").expect("list cache");
    let list = cached.as_ref().map(|cache| &cache["8113"]);
    ensure(
        mdblist.is_none() || list.is_some_and(Value::is_object),
        || "list 8113 was not cached".into(),
    )?;
    let want = expected(server, &inspect, list).await;
    let have = members(&inspect, id).await?;
    ensure(have == want && have.len() >= 3, || {
        format!("members {have:?}, expected {want:?}")
    })?;

    let again = server.run(&open, mdblist, false).await;
    ensure(again.is_ok() && again.changes.is_empty(), || {
        format!("second run: {again}")
    })?;

    state
        .remove("seasons/lists.json")
        .expect("drop the list cache");
    let failing = server.config(dir, &season(name, true, &["Die Hard", "Elf"], true));
    let frozen = server.run(&failing, Some(BAD_MDBLIST_KEY), false).await;
    ensure(
        frozen.changes.is_empty() && frozen.errors.len() >= 2,
        || format!("run with a failing list: {frozen}"),
    )?;
    ensure(
        frozen.errors.iter().all(|e| !e.contains(BAD_MDBLIST_KEY)),
        || "the MDBList key leaked into an error".into(),
    )?;
    ensure(members(&inspect, id).await? == have, || {
        "a failing list changed the collection".into()
    })?;

    let closed = server.config(dir, &season(name, false, &["Die Hard"], mdblist.is_some()));
    let deleted = server.run(&closed, mdblist, false).await;
    ensure(deleted.is_ok() && actions(&deleted) == ["delete"], || {
        format!("closing run: {deleted}")
    })?;
    ensure(find(&inspect, name).await?.is_none(), || {
        "the collection survived the end of its season".into()
    })?;
    let recorded: Option<Value> = state.load_opt("seasons/collections.json").expect("state");
    ensure(recorded.is_some_and(|r| r.get("e2e").is_none()), || {
        "the season's collection is still recorded".into()
    })
}

#[tokio::test]
async fn season_collection_lifecycle() {
    let Some(server) = Server::from_env() else {
        eprintln!("VETRINA_E2E_JELLYFIN_URL is not set; skipping");
        return;
    };
    let dir =
        Scratch(std::env::temp_dir().join(format!("vetrina-e2e-seasons-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).expect("scratch dir");
    let name = format!("vetrina-test-seasons-e2e-{}", std::process::id());

    let outcome = lifecycle(&server, &dir.0, &name).await;

    let cleanup = server.client(&dir.0, Mode::Live).await;
    if let Ok(Some(id)) = find(&cleanup, &name).await {
        let _ = cleanup.delete_collection(id).await;
    }
    outcome.expect("season lifecycle");
}
