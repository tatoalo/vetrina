use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::{mdblist, run};
use crate::config::{Config, HttpConfig};
use crate::http::{Http, RetryPolicy};
use crate::jellyfin::Mode;
use crate::job::{Cancel, Context};
use crate::secret::{Secret, Secrets};
use crate::state::StateStore;
use crate::testkit::{MockServer, NEW_BOXSET, Reply, TempDir, client, fake_jellyfin};

async fn context(jellyfin: &MockServer, dir: &TempDir, seasons: &str) -> Context {
    let text = format!(
        "state_dir = \"{}\"\n[jellyfin]\nurl = \"{}\"\nlibraries = [\"Movies\", \"Shows\"]\n{seasons}",
        dir.path().display(),
        jellyfin.url()
    );
    let config = Config::from_toml(&text, Path::new("test.toml")).expect("config");
    Context {
        job: "seasons",
        dry_run: false,
        now: config.timezone.now(),
        config: Arc::new(config),
        jellyfin: client(jellyfin, dir, Mode::Live).await,
        state: StateStore::open(dir.path()).expect("state"),
        http: Http::new(&HttpConfig::default())
            .expect("http")
            .with_policy(RetryPolicy {
                retries: 1,
                base_delay: Duration::from_millis(1),
                max_delay: Duration::from_millis(1),
            }),
        secrets: Arc::new(Secrets::new(Some(Secret::new("sekrit-key")), None)),
        cancel: Cancel::default(),
    }
}

#[tokio::test]
async fn a_failing_list_leaves_the_collection_untouched() {
    let jellyfin = MockServer::start(fake_jellyfin()).await;
    let mdblist = MockServer::start(|_| Reply::status(503)).await;
    let dir = TempDir::new();
    let owned = json!({ "collections": [NEW_BOXSET] }).to_string();
    std::fs::write(dir.path().join(".owned-collections.json"), owned).expect("owned");
    let recorded = json!({ "christmas": { "id": NEW_BOXSET, "name": "Ours" } }).to_string();
    std::fs::create_dir_all(dir.path().join("seasons")).expect("seasons dir");
    std::fs::write(dir.path().join("seasons/collections.json"), &recorded).expect("record");
    let ctx = context(
        &jellyfin,
        &dir,
        "[[seasons.season]]\nkey = \"christmas\"\nname = \"Ours\"\nwindow = \"01-01..12-31\"\nlists = [8113]\ninclude = [\"Alpha\", \"Bravo\", \"Charlie\"]\n",
    )
    .await;

    let report = run(&ctx, mdblist.url()).await.expect("run");

    assert!(report.changes.is_empty(), "{report}");
    assert_eq!(report.errors.len(), 2, "{report}");
    assert!(report.errors.iter().all(|e| !e.contains("sekrit-key")));
    assert!(
        jellyfin.requests().iter().all(|r| r.method == "GET"),
        "{:?}",
        jellyfin.requests()
    );
    assert_eq!(mdblist.requests().len(), 2);
    let after = std::fs::read_to_string(dir.path().join("seasons/collections.json"));
    assert_eq!(after.expect("record kept"), recorded);
}

#[tokio::test]
async fn lists_follow_the_cursor_and_are_cached() {
    let jellyfin = MockServer::start(fake_jellyfin()).await;
    let mdblist = MockServer::start(|request| {
        assert_eq!(request.path, "/lists/someone/xmas/items");
        assert_eq!(request.param("limit").as_deref(), Some("1000"));
        assert_eq!(request.param("apikey").as_deref(), Some("sekrit-key"));
        match request.param("cursor").as_deref() {
            None => Reply::json(json!({
                "movies": [{ "id": 771, "imdb_id": "tt0099785" }, { "id": 5, "imdb_id": null }],
                "shows": [],
                "pagination": { "has_more": true, "next_cursor": "next" },
            })),
            Some("next") => Reply::json(json!({
                "movies": [],
                "shows": [{ "id": 111625, "imdb_id": "TT1758589" }],
                "pagination": { "has_more": false },
            })),
            Some(_) => Reply::status(400),
        }
    })
    .await;
    let dir = TempDir::new();
    let ctx = context(&jellyfin, &dir, "").await;
    let list = mdblist::ListRef::parse("https://mdblist.com/lists/someone/xmas/").expect("ref");
    let wanted = [&list].into_iter().collect();
    let mut report = ctx.report();

    for _ in 0..2 {
        let lists = mdblist::lists(&ctx, mdblist.url(), &wanted, &wanted, 24, &mut report)
            .await
            .expect("lists");
        let fetched = &lists[&list];
        assert_eq!(
            fetched.imdb.iter().map(String::as_str).collect::<Vec<_>>(),
            ["tt0099785", "tt1758589"]
        );
        assert_eq!(
            fetched.tmdb_movies.iter().copied().collect::<Vec<_>>(),
            [5, 771]
        );
        assert_eq!(
            fetched.tmdb_shows.iter().copied().collect::<Vec<_>>(),
            [111625]
        );
    }
    assert!(report.is_ok(), "{report}");
    assert_eq!(mdblist.requests().len(), 2);
}
