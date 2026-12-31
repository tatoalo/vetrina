use std::path::Path;

use hyper::header::{
    ALLOW, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS,
};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{Value, json};

use bytes::Bytes;

use super::images::small;
use super::{Body, CSP, Web};
use crate::app::App;
use crate::config::Config;
use crate::journal::JOURNAL_FILE;
use crate::posters::store::fnv;
use crate::secret::{Secret, Secrets};
use crate::state::{Lock, StateStore};
use crate::testkit::{MockServer, Reply, TempDir};

const OFFLINE: &str = "http://127.0.0.1:9";
const ACTIONS: &str = "[web]\nactions = true\n";
const FROM_THE_PAGE: [(&str, &str); 4] = [
    ("x-vetrina-action", "1"),
    ("sec-fetch-site", "same-origin"),
    ("host", "dash.example"),
    ("origin", "https://dash.example"),
];

fn web(dir: &TempDir) -> Web {
    web_at(dir, OFFLINE, Secrets::default(), "")
}

fn web_at(dir: &TempDir, jellyfin: &str, secrets: Secrets, extra: &str) -> Web {
    let text = format!(
        "state_dir = {:?}\n[jellyfin]\nurl = {jellyfin:?}\nlibraries = [\"Movies\"]\n{extra}",
        dir.path()
    );
    let config = Config::from_toml(&text, Path::new("test.toml")).expect("config");
    let app = App::new(config, Secret::new("test-key"), secrets).expect("app");
    Web::new(&app, false).expect("web")
}

async fn send(web: &Web, method: Method, uri: &str) -> Response<Body> {
    act(web, method, uri, &[]).await
}

async fn act(web: &Web, method: Method, uri: &str, headers: &[(&str, &str)]) -> Response<Body> {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    web.handle(request.body(Body::new(Bytes::new())).expect("request"))
        .await
}

async fn body(response: Response<Body>) -> Value {
    use http_body_util::BodyExt;
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("json")
}

#[tokio::test]
async fn only_reads_are_answered_and_every_answer_is_locked_down() {
    let dir = TempDir::new();
    let web = web(&dir);
    for method in [
        Method::POST,
        Method::PUT,
        Method::DELETE,
        Method::PATCH,
        Method::OPTIONS,
    ] {
        let refused = send(&web, method, "/api/overview").await;
        assert_eq!(refused.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(refused.headers()[ALLOW], "GET, HEAD");
        assert_eq!(refused.headers()[CONTENT_SECURITY_POLICY], CSP);
    }
    let overview = send(&web, Method::GET, "/api/overview").await;
    assert_eq!(overview.status(), StatusCode::OK);
    let headers = overview.headers();
    assert_eq!(headers[CONTENT_SECURITY_POLICY], CSP);
    assert_eq!(headers[X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(headers[REFERRER_POLICY], "no-referrer");
    assert_eq!(headers[CACHE_CONTROL], "no-store");
    let overview = body(overview).await;
    assert_eq!(overview["jellyfin"]["reachable"], json!(false));
    assert!(!overview.to_string().contains("test-key"));
}

#[tokio::test]
async fn the_app_manifest_and_its_icons_are_served() {
    let dir = TempDir::new();
    let web = web(&dir);
    let response = send(&web, Method::GET, "/manifest.webmanifest").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[CONTENT_TYPE],
        "application/manifest+json"
    );
    let manifest = body(response).await;
    assert_eq!(manifest["display"], "standalone");
    let shortcuts = manifest["shortcuts"].as_array().expect("shortcuts");
    let icons: Vec<&Value> = [&manifest]
        .into_iter()
        .chain(shortcuts)
        .flat_map(|entry| entry["icons"].as_array().expect("icons"))
        .collect();
    for icon in icons {
        let src = icon["src"].as_str().expect("src");
        let served = send(&web, Method::GET, &format!("/{src}")).await;
        assert_eq!(served.status(), StatusCode::OK, "{src}");
        assert_eq!(served.headers()[CONTENT_TYPE], "image/png", "{src}");
    }
}

#[tokio::test]
async fn remote_posters_come_only_from_addresses_in_state() {
    let dir = TempDir::new();
    let state = StateStore::open(dir.path()).expect("state");
    let known = "http://posters.invalid/known.jpg";
    let pools = json!({
        "rules": "old",
        "items": {
            "20000000000000000000000000000001": {
                "fetched": "2026-12-18T03:30:00Z",
                "posters": [{
                    "url": known,
                    "lang": "en",
                    "provider": "TheMovieDb",
                    "width": 1000,
                    "height": 1500
                }]
            }
        }
    });
    state.save("posters/pools.json", &pools).expect("pools");
    let web = web(&dir);
    let path = |url: &str| format!("/img/remote/{:016x}", fnv(url.as_bytes()));

    let unknown = send(
        &web,
        Method::GET,
        &path("https://posters.invalid/other.jpg"),
    )
    .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let malformed = send(&web, Method::GET, "/img/remote/https%3A%2F%2Fexample.org").await;
    assert_eq!(malformed.status(), StatusCode::NOT_FOUND);
    let plain_http = send(&web, Method::GET, &path(known)).await;
    assert_eq!(plain_http.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn error_texts_never_carry_a_secret() {
    let leaked = "llm-secret-value";
    let jellyfin = MockServer::start(move |_| {
        Reply::json(json!({ "title": "Unauthorized", "detail": format!("token {leaked} refused") }))
            .with_status(500)
    })
    .await;
    let dir = TempDir::new();
    let state = StateStore::open(dir.path()).expect("state");
    let journal = json!({
        "runs": [{
            "job": "posters",
            "started": "2026-12-18T03:30:00Z",
            "millis": 10,
            "trigger": "scheduled",
            "errors": [format!("the assistant answered with {leaked}")]
        }]
    });
    state.save(JOURNAL_FILE, &journal).expect("journal");
    let web = web_at(
        &dir,
        jellyfin.url(),
        Secrets::new(None, Some(Secret::new(leaked))),
        "",
    );
    for uri in [
        "/api/overview",
        "/api/activity",
        "/img/poster/20000000000000000000000000000001",
    ] {
        let answer = body(send(&web, Method::GET, uri).await).await.to_string();
        assert!(answer.contains("[redacted]"), "{uri}: {answer}");
        assert!(!answer.contains(leaked), "{uri}: {answer}");
    }
}

#[tokio::test]
async fn activity_filters_count_only_what_they_keep() {
    let dir = TempDir::new();
    let run = |job: &str, errors: Value| json!({ "job": job, "started": "2026-12-18T03:30:00Z", "millis": 1, "trigger": "manual", "errors": errors });
    let journal = json!({ "runs": [
        run("posters", json!([])),
        run("posters", json!(["boom"])),
        run("seasons", json!(["boom"])),
    ]});
    StateStore::open(dir.path())
        .expect("state")
        .save(JOURNAL_FILE, &journal)
        .expect("journal");
    let web = web(&dir);
    for (query, total, kept) in [
        ("", 3, 3),
        ("job=posters", 2, 2),
        ("errors=1", 2, 2),
        ("job=posters&errors=1", 1, 1),
        ("job=posters&offset=1&limit=5", 2, 1),
        ("job=unknown", 0, 0),
    ] {
        let answer = body(send(&web, Method::GET, &format!("/api/activity?{query}")).await).await;
        assert_eq!(answer["total"], json!(total), "{query}");
        assert_eq!(
            answer["runs"].as_array().map(Vec::len),
            Some(kept),
            "{query}"
        );
    }
}

#[tokio::test]
async fn actions_need_the_switch_and_the_dashboard_page() {
    let dir = TempDir::new();
    let off = web(&dir);
    let refused = act(&off, Method::POST, "/api/pools", &FROM_THE_PAGE).await;
    assert_eq!(refused.status(), StatusCode::METHOD_NOT_ALLOWED);
    let status = body(send(&off, Method::GET, "/api/pools").await).await;
    assert_eq!(status["running"], json!(false));

    let on = web_at(&dir, OFFLINE, Secrets::default(), ACTIONS);
    for (method, uri) in [(Method::POST, "/api/overview"), (Method::PUT, "/api/pools")] {
        let refused = act(&on, method, uri, &FROM_THE_PAGE).await;
        assert_eq!(refused.status(), StatusCode::METHOD_NOT_ALLOWED, "{uri}");
    }
    let with = |name: &str, value: &'static str| -> Vec<(&'static str, &'static str)> {
        FROM_THE_PAGE
            .iter()
            .map(|&(known, sent)| (known, if known == name { value } else { sent }))
            .collect()
    };
    for headers in [
        FROM_THE_PAGE[1..].to_vec(),
        with("sec-fetch-site", "cross-site"),
        with("origin", "https://elsewhere.example"),
        with("origin", "https://dash.example:8443"),
        with("origin", "null"),
    ] {
        let refused = act(&on, Method::POST, "/api/pools", &headers).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{headers:?}");
        assert!(body(refused).await["error"].is_string());
    }
}

#[tokio::test]
async fn an_action_names_the_job_that_holds_the_lock() {
    let dir = TempDir::new();
    let web = web_at(&dir, OFFLINE, Secrets::default(), ACTIONS);
    let lock = StateStore::open(dir.path())
        .expect("state")
        .try_lock(Lock::Jobs)
        .expect("lock");
    lock.claim("posters");
    for uri in [
        "/api/pools",
        "/api/titles/20000000000000000000000000000001/pool",
    ] {
        let busy = act(&web, Method::POST, uri, &FROM_THE_PAGE).await;
        assert_eq!(busy.status(), StatusCode::CONFLICT, "{uri}");
        assert_eq!(body(busy).await["busy"], json!("posters"));
    }
}

#[test]
fn small_pictures_are_derived_only_for_two_hosts() {
    assert_eq!(
        small("https://image.tmdb.org/t/p/original/abc.jpg").as_deref(),
        Some("https://image.tmdb.org/t/p/w500/abc.jpg")
    );
    assert_eq!(
        small("https://assets.fanart.tv/fanart/movies/603/movieposter/x.jpg").as_deref(),
        Some("https://assets.fanart.tv/bigpreview/movies/603/movieposter/x.jpg")
    );
    for url in [
        "https://image.tmdb.org/t/p/w780/abc.jpg",
        "https://image.tmdb.org/original/abc.jpg",
        "https://images.tmdb.org/t/p/original/abc.jpg",
        "https://image.tmdb.org.example/t/p/original/abc.jpg",
        "https://assets.fanart.tv/preview/movies/603/x.jpg",
        "https://fanart.tv/fanart/movies/603/x.jpg",
        "https://artworks.thetvdb.com/banners/posters/1.jpg",
        "not an address",
    ] {
        assert_eq!(small(url), None, "{url}");
    }
}

async fn submit(web: &Web, uri: &str, payload: Value) -> Response<Body> {
    let mut request = Request::builder().method(Method::POST).uri(uri);
    for (name, value) in FROM_THE_PAGE {
        request = request.header(name, value);
    }
    web.handle(
        request
            .body(Body::new(Bytes::from(payload.to_string())))
            .expect("request"),
    )
    .await
}

fn pool_for_alpha(dir: &TempDir) {
    let state = StateStore::open(dir.path()).expect("state");
    state.save("posters/pools.json",&json!({
        "rules":"old","items":{(crate::testkit::MOVIE_A):{
            "fetched":"2026-12-18T03:30:00Z",
            "posters":[{"url":"https://art.invalid/1","lang":"en","provider":"TheMovieDb","width":900,"height":1350}]
        }}
    })).expect("pool");
}

#[tokio::test]
async fn pool_refresh_links_copies_and_counts_only_winners_after_a_priority_change() {
    use crate::posters::print::{Print, painted};
    use crate::posters::store::PRINTS_FILE;
    use crate::testkit::{MOVIE_A, fake_jellyfin};

    let dir = TempDir::new();
    let state = StateStore::open(dir.path()).unwrap();
    let print = Print::of_rgb(96, 144, &painted(1, 96, 144)).unwrap();
    let thumb = "https://art.invalid/thumb";
    state
        .save(
            PRINTS_FILE,
            &json!({"prints": {
                (thumb): {"used": jiff::Timestamp::now(), "print": print}
            }}),
        )
        .unwrap();
    let fallback = fake_jellyfin();
    let jellyfin = MockServer::start(move |request| {
        if request.path.ends_with("/RemoteImages") {
            let images = ["TheMovieDb", "Fanart"].map(|provider| {
                json!({
                    "ProviderName": provider, "Language": "en", "Width": 1000, "Height": 1500,
                    "Url": format!("https://art.invalid/{provider}"), "ThumbnailUrl": thumb
                })
            });
            return Reply::json(json!({"Images":images, "TotalRecordCount":2}));
        }
        fallback(request)
    })
    .await;
    let web = web_at(&dir, jellyfin.url(), Secrets::default(), ACTIONS);
    let title = format!("/api/titles/{MOVIE_A}");
    for (winner, copy) in [("Fanart", "TheMovieDb"), ("TheMovieDb", "Fanart")] {
        let result =
            body(act(&web, Method::POST, &format!("{title}/pool"), &FROM_THE_PAGE).await).await;
        assert_eq!(result["posters"], 1);
        assert_eq!(result["aside"], 1);
        let detail = body(send(&web, Method::GET, &title).await).await;
        let pool = &detail["pool"];
        assert_eq!(pool["usable"], true);
        assert_eq!(pool["posters"][0]["provider"], winner);
        assert_eq!(pool["posters"][0]["next_try"], false);
        assert_eq!(pool["aside"][0]["provider"], copy);
        assert_eq!(pool["aside"][0]["alike"], pool["posters"][0]["key"]);
        assert!(!pool.to_string().contains("art.invalid"));
        let overview = body(send(&web, Method::GET, "/api/overview").await).await;
        assert_eq!(overview["mix"]["aside"], 1);
        assert_eq!(overview["mix"]["pools"]["providers"], json!({(winner):1}));
        let activity = body(send(&web, Method::GET, "/api/activity").await).await;
        assert_eq!(activity["runs"][0]["aside"], 1);
        if winner == "Fanart" {
            let save = json!({"previous":["Fanart"], "priority":["TheMovieDb","Fanart"]});
            assert_eq!(
                submit(&web, "/api/priority", save).await.status(),
                StatusCode::OK
            );
        }
    }
    assert!(
        jellyfin
            .requests()
            .iter()
            .all(|request| request.method == "GET")
    );
}

#[tokio::test]
async fn next_poster_can_be_chosen_cleared_and_applied_now() {
    use crate::jellyfin::Image;
    use crate::posters::store::Store;
    use crate::testkit::{MOVIE_A, fake_jellyfin};

    let dir = TempDir::new();
    let fallback = fake_jellyfin();
    let jellyfin = MockServer::start(move |request| {
        if request.path.ends_with("/RemoteImages") {
            let images = ["TheMovieDb", "Fanart"].map(|provider| {
                json!({
                    "ProviderName": provider, "Language": "en", "Width": 1000, "Height": 1500,
                    "Url": format!("https://art.invalid/{provider}")
                })
            });
            return Reply::json(json!({"Images": images, "TotalRecordCount": 2}));
        }
        fallback(request)
    })
    .await;
    let web = web_at(&dir, jellyfin.url(), Secrets::default(), ACTIONS);
    let title = format!("/api/titles/{MOVIE_A}");
    let next = format!("{title}/next");
    let refreshed =
        body(act(&web, Method::POST, &format!("{title}/pool"), &FROM_THE_PAGE).await).await;
    assert_eq!(refreshed["posters"], 2);
    let detail = body(send(&web, Method::GET, &title).await).await;
    let target = detail["pool"]["posters"]
        .as_array()
        .expect("posters")
        .iter()
        .find(|poster| poster["on_display"] == false)
        .expect("alternative")
        .clone();
    let key = target["key"].as_str().expect("key").to_owned();
    assert_eq!(target["pick"], true);
    assert_eq!(target["pinned"], false);

    let chosen = submit(&web, &next, json!({"key": key, "apply": false})).await;
    assert_eq!(chosen.status(), StatusCode::OK);
    assert_eq!(body(chosen).await["next"], key);
    let detail = body(send(&web, Method::GET, &title).await).await;
    let target = detail["pool"]["posters"]
        .as_array()
        .expect("posters")
        .iter()
        .find(|poster| poster["key"] == key.as_str())
        .expect("chosen")
        .clone();
    assert_eq!(target["pinned"], true);
    assert_eq!(target["next_try"], true);
    assert_eq!(target["clear"], true);

    let cleared = submit(&web, &next, json!({"key": null, "apply": false})).await;
    assert_eq!(cleared.status(), StatusCode::OK);
    assert_eq!(body(cleared).await["next"], Value::Null);
    let detail = body(send(&web, Method::GET, &title).await).await;
    assert!(
        detail["pool"]["posters"]
            .as_array()
            .expect("posters")
            .iter()
            .all(|poster| poster["pinned"] == false)
    );

    let state = StateStore::open(dir.path()).expect("state");
    Store::new(&state, true)
        .save_original(
            crate::model::ItemId::parse(MOVIE_A).expect("id"),
            &Image {
                content_type: "image/jpeg".into(),
                bytes: Bytes::from_static(b"original"),
            },
        )
        .expect("original");
    let applied = submit(&web, &next, json!({"key": key, "apply": true})).await;
    assert_eq!(applied.status(), StatusCode::OK);
    assert_eq!(body(applied).await["applied"], true);
    let detail = body(send(&web, Method::GET, &title).await).await;
    let target = detail["pool"]["posters"]
        .as_array()
        .expect("posters")
        .iter()
        .find(|poster| poster["key"] == key.as_str())
        .expect("applied");
    assert_eq!(target["on_display"], true);
    assert_eq!(target["pinned"], false);
    assert!(jellyfin.requests().iter().any(|request| {
        request.method == "POST"
            && request.path.ends_with("/RemoteImages/Download")
            && request
                .param("imageUrl")
                .is_some_and(|url| url.starts_with("https://art.invalid/"))
    }));
    let activity = body(send(&web, Method::GET, "/api/activity?job=posters.next").await).await;
    let actions: Vec<&str> = activity["runs"][0]["changes"]
        .as_array()
        .expect("changes")
        .iter()
        .filter_map(|change| change["action"].as_str())
        .collect();
    assert!(actions.contains(&"rotate"), "{activity}");
}

#[tokio::test]
async fn blacklist_action_filters_the_title_pool_and_can_be_restored() {
    use crate::testkit::{MOVIE_A, fake_jellyfin};
    let dir = TempDir::new();
    let jellyfin = MockServer::start(fake_jellyfin()).await;
    let uri = "https://art.invalid/blacklisted";
    let state = StateStore::open(dir.path()).expect("state");
    state
        .save(
            "posters/pools.json",
            &json!({"rules":"old","items":{(MOVIE_A):{
                "fetched":"2026-12-18T03:30:00Z",
                "posters":[
                    {"url":"https://art.invalid/allowed","lang":"en","provider":"TheMovieDb","width":900,"height":1350},
                    {"url":uri,"lang":"en","provider":"Fanart","width":1000,"height":1500}
                ]
            }}}),
        )
        .expect("pool");
    let web = web_at(&dir, jellyfin.url(), Secrets::default(), ACTIONS);
    let title = format!("/api/titles/{MOVIE_A}");
    let key = format!("{:016x}", fnv(uri.as_bytes()));
    let path = format!("{title}/blacklist");

    let response = submit(&web, &path, json!({"key": key, "blacklisted": true})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let detail = body(send(&web, Method::GET, &title).await).await;
    assert_eq!(
        detail["pool"]["posters"].as_array().expect("posters").len(),
        1
    );
    assert_eq!(detail["pool"]["posters"][0]["provider"], "TheMovieDb");
    assert_eq!(detail["pool"]["blacklisted"][0]["key"], key);
    assert_eq!(detail["pool"]["blacklisted"][0]["restore"], true);
    assert!(!detail.to_string().contains("art.invalid"));

    let response = submit(&web, &path, json!({"key": key, "blacklisted": false})).await;
    assert_eq!(response.status(), StatusCode::OK);
    let detail = body(send(&web, Method::GET, &title).await).await;
    assert_eq!(
        detail["pool"]["posters"].as_array().expect("posters").len(),
        2
    );
    assert!(
        detail["pool"]["blacklisted"]
            .as_array()
            .expect("blacklisted")
            .is_empty()
    );
}

#[tokio::test]
async fn priority_requires_the_current_known_providers_and_survives_restart() {
    let dir = TempDir::new();
    pool_for_alpha(&dir);
    let web = web_at(&dir, OFFLINE, Secrets::default(), ACTIONS);
    let path = "/api/priority";
    for invalid in [
        json!(["Fanart", "Unknown"]),
        json!(["Fanart", "Fanart"]),
        json!(["Fanart"]),
    ] {
        let response = submit(
            &web,
            path,
            json!({"previous":["Fanart"],"priority":invalid}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let save = json!({"previous":["Fanart"],"priority":["TheMovieDb","Fanart"]});
    assert_eq!(
        submit(&web, path, save.clone()).await.status(),
        StatusCode::OK
    );
    let reopened = web_at(&dir, OFFLINE, Secrets::default(), ACTIONS);
    assert_eq!(
        submit(&reopened, path, save.clone()).await.status(),
        StatusCode::BAD_REQUEST
    );
    let overview = body(send(&reopened, Method::GET, "/api/overview").await).await;
    assert_eq!(overview["posters"]["provider_priority"], save["priority"]);
    assert_eq!(overview["posters"]["pools_current"], false);
    assert_eq!(
        body(
            submit(
                &reopened,
                path,
                json!({"previous":save["priority"],"priority":null})
            )
            .await
        )
        .await["priority"],
        json!(["Fanart"])
    );
    assert_eq!(
        act(&reopened, Method::POST, path, &[]).await.status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn the_source_switch_overrides_the_config_until_it_matches_again() {
    let dir = TempDir::new();
    let path = "/api/sources";
    let posters = "[posters]\nenabled = true\n";
    let on = json!({"alternativemovieposters": true});
    let off = web_at(&dir, OFFLINE, Secrets::default(), posters);
    assert_eq!(
        submit(&off, path, on.clone()).await.status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    let extra = format!("{ACTIONS}{posters}");
    let web = web_at(&dir, OFFLINE, Secrets::default(), &extra);
    assert_eq!(
        body(submit(&web, path, on).await).await["alternativemovieposters"],
        json!({"enabled": true, "configured": false})
    );
    let reopened = web_at(&dir, OFFLINE, Secrets::default(), &extra);
    let overview = body(send(&reopened, Method::GET, "/api/overview").await).await;
    assert_eq!(
        overview["sources"]["alternativemovieposters"]["enabled"],
        true
    );
    let file = StateStore::open(dir.path())
        .expect("state")
        .path(crate::posters::SOURCES_FILE)
        .expect("path");
    assert!(file.exists());
    let back = submit(&reopened, path, json!({"alternativemovieposters": false})).await;
    assert_eq!(back.status(), StatusCode::OK);
    assert!(!file.exists());
}

#[tokio::test]
async fn one_opt_in_creates_one_poster_per_schedule_and_rotates_it_without_review() {
    use crate::job::Cancel;
    use crate::journal::Trigger;
    use crate::posters::{generated, store::Store};
    use crate::testkit::{MOVIE_A, fake_jellyfin};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let dir = TempDir::new();
    pool_for_alpha(&dir);
    let fallback = fake_jellyfin();
    let jellyfin = MockServer::start(move |request| {
        if request.path.ends_with("/RemoteImages") {
            return Reply::json(json!({"Images":[{"Url":"https://art.invalid/1","Language":"en","ProviderName":"TheMovieDb","Width":900,"Height":1350}],"TotalRecordCount":1}));
        }
        if request.path == "/Items" && let Some(id) = request.param("ids") && !id.contains(',') {
            return Reply::json(json!({"Items":[{
                "Name":"Alpha","Type":"Movie","Id":id, "Path":"/media/movies/Alpha",
                "Genres":["Mystery"], "Overview":"A writer vanishes in a snowstorm.", "ProductionYear":1990,
                "Tags":["private-tag"],"ImageTags":{"Primary":"tag"}
            }]}));
        }
        fallback(request)
    }).await;
    let jpeg = crate::picture::Picture::blank(400, 600)
        .encode_jpeg(90)
        .expect("jpeg");
    let model = MockServer::start(move |request| match request.path.as_str() {
        "/chat/completions" => Reply::json(
            json!({"choices":[{"message":{"content":"A snowy landscape at midnight."}}]}),
        ),
        "/images" => Reply::json(json!({"data":[{"b64_json":STANDARD.encode(&jpeg)}]})),
        _ => Reply::status(400),
    })
    .await;
    let config = format!(
        r#"state_dir={:?}
[jellyfin]
url={:?}
libraries=["Movies"]
[web]
enabled=true
actions=true
[posters]
enabled=true
pool_size=2
[curator]
enabled=true
base_url={:?}
model='text'
image_model='image'
"#,
        dir.path(),
        jellyfin.url(),
        model.url()
    );
    let app = App::new(
        Config::from_toml(&config, Path::new("test.toml")).expect("config"),
        Secret::new("test-key"),
        Secrets::new(None, Some(Secret::new("hidden-key"))),
    )
    .expect("app");
    let run = async |job: &str, dry, trigger| {
        let report = app
            .execute_from(app.job(job).expect("job"), dry, &Cancel::default(), trigger)
            .await;
        assert!(report.is_ok(), "{report}");
    };
    let mut web = Web::new(&app, false).expect("web");
    let path = "/api/generation";
    let view = body(send(&web, Method::GET, "/api/overview").await).await;
    assert_eq!(view["generation"]["enabled"], false);
    assert_eq!(view["generation"].get("image_host"), Some(&Value::Null));
    run("posters", false, Trigger::Scheduled).await;
    assert!(model.requests().is_empty());
    assert_eq!(
        submit(&web, path, json!({"enabled":true,"setting":"stale"}))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let setting = &view["generation"]["setting"];
    assert_eq!(
        submit(&web, path, json!({"enabled":true,"setting":setting}))
            .await
            .status(),
        StatusCode::OK
    );
    let restarted = Web::new(&app, false).expect("restart");
    assert_eq!(
        body(send(&restarted, Method::GET, "/api/overview").await).await["generation"]["enabled"],
        true
    );
    run("posters", false, Trigger::Manual).await;
    run("posters.pools", false, Trigger::Manual).await;
    run("posters", true, Trigger::Scheduled).await;
    assert!(model.requests().is_empty());
    run("posters", false, Trigger::Scheduled).await;
    assert_eq!(model.requests().len(), 2);
    let artwork = || {
        app.state()
            .load::<generated::Artwork>(generated::FILE)
            .expect("artwork")
    };
    let art = artwork();
    assert_eq!(art.len(), 1);
    let first = *art.keys().next().expect("first generated poster");
    let id = first.to_string();
    let get =
        async |item| body(send(&web, Method::GET, &format!("/api/titles/{item}")).await).await;
    let details = get(first).await;
    let poster = &details["pool"]["posters"][1];
    assert_eq!(poster["provider"], "Generated");
    assert_eq!(poster["generated"]["model"], "image");
    assert_eq!(poster["next_try"], true);
    let url = format!(
        "/img/remote/{}",
        poster["key"].as_str().expect("remote key")
    );
    assert_eq!(send(&web, Method::GET, &url).await.status(), StatusCode::OK);
    run("posters.pools", false, Trigger::Manual).await;
    assert_eq!(
        get(first).await["pool"]["posters"][1]["provider"],
        "Generated"
    );
    assert!(jellyfin.requests().iter().all(|r| r.method == "GET"));

    // The following run may now rotate the first image, and can create one more.
    Store::new(app.state(), true)
        .save_original(
            first,
            &crate::jellyfin::Image {
                content_type: "image/jpeg".into(),
                bytes: Bytes::from_static(b"original"),
            },
        )
        .expect("original");
    run("posters", false, Trigger::Scheduled).await;
    assert_eq!(model.requests().len(), 4);
    let art = artwork();
    assert_eq!(art.len(), 2);
    let second = *art
        .keys()
        .find(|&&item| item != first)
        .expect("another title");
    assert_eq!(get(first).await["provider"], "Generated");
    let writes: Vec<_> = jellyfin
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| r.path)
        .collect();
    assert_eq!(writes, vec![format!("/Items/{id}/Images/Primary")]);
    let second_details = get(second).await;
    let key = &second_details["pool"]["posters"][1]["generated"]["withdraw"];
    let path_withdraw = format!("/api/titles/{second}/withdraw");
    assert_eq!(
        submit(&web, &path_withdraw, json!({"key":"wrong"}))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    // Simulate a cleanup failure after a successful withdrawal, even when running as root.
    let path_image = art[&second].as_ref().expect("print").path(second);
    app.state().remove(&path_image).expect("remove test file");
    std::fs::create_dir(app.state().path(&path_image).expect("path")).expect("directory");
    let withdrawn = submit(&web, &path_withdraw, json!({"key":key})).await;
    assert_eq!(withdrawn.status(), StatusCode::OK);
    let response = body(withdrawn).await;
    assert_eq!(response["withdrawn"], true);
    assert!(
        response["warning"]
            .as_str()
            .expect("warning")
            .contains(&path_image)
    );
    let journal = app
        .state()
        .load::<crate::journal::Journal>(JOURNAL_FILE)
        .expect("journal");
    let last = journal.runs.last().expect("withdrawal");
    assert_eq!(last.changes[0].action, "withdraw");
    assert_eq!(last.errors.len(), 1);
    assert!(artwork()[&second].is_none());
    assert_eq!(
        get(second).await["pool"]["posters"]
            .as_array()
            .expect("pool")
            .len(),
        1
    );
    assert_eq!(
        submit(&web, path, json!({"enabled":false,"setting":setting}))
            .await
            .status(),
        StatusCode::OK
    );
    run("posters", false, Trigger::Scheduled).await;
    assert_eq!(model.requests().len(), 4);
    assert!(!get(first).await.to_string().contains("hidden-key"));

    // Fill the last title's remote pool. It is still eligible after we switch back on.
    let store = Store::new(app.state(), true);
    let mut pools = store.pools().expect("pools");
    let (&third, full) = pools
        .items
        .iter_mut()
        .find(|(item, _)| **item != first && **item != second)
        .expect("third title");
    let mut extra = full.posters[0].clone();
    extra.url = "https://art.invalid/2".into();
    full.posters.push(extra);
    store.save_pools(&pools).expect("full remote pool");
    store
        .save_original(
            third,
            &crate::jellyfin::Image {
                content_type: "image/jpeg".into(),
                bytes: Bytes::from_static(b"original"),
            },
        )
        .expect("original");
    assert_eq!(
        submit(&web, path, json!({"enabled":true,"setting":setting}))
            .await
            .status(),
        StatusCode::OK
    );
    run("posters", false, Trigger::Scheduled).await;
    assert_eq!(model.requests().len(), 6);
    assert!(artwork()[&third].is_some());
    assert_eq!(
        get(third).await["pool"]["posters"][2]["provider"],
        "Generated"
    );
    assert!(artwork()[&second].is_none());
    run("posters", false, Trigger::Scheduled).await;
    web.dry_run = true;
    assert_eq!(
        submit(&web, path, json!({"enabled":true,"setting":setting}))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let calls = model.requests();
    assert_eq!(calls.len(), 6);
    let chat: Value = serde_json::from_slice(&calls[0].body).expect("chat");
    let metadata: Value =
        serde_json::from_str(chat["messages"][1]["content"].as_str().expect("message"))
            .expect("metadata");
    assert_eq!(
        metadata,
        json!({"title":"Alpha","type":"Movie","year":1990,"genres":["Mystery"],"synopsis":"A writer vanishes in a snowstorm."})
    );
    let image: Value = serde_json::from_slice(&calls[1].body).expect("image");
    assert!(
        image["prompt"]
            .as_str()
            .expect("prompt")
            .contains("snowy landscape")
    );
    for request in &calls {
        let data = String::from_utf8_lossy(&request.body);
        for private in [MOVIE_A, &id, "private-tag", "/media/", "hidden-key"] {
            assert!(!data.contains(private));
        }
    }
}

#[tokio::test]
async fn history_joins_the_published_revision_and_reports_overlapping_rules() {
    use crate::job::Cancel;
    use crate::journal::Trigger;
    use crate::testkit::{MOVIE_A, MOVIE_B, MOVIE_C, fake_jellyfin};
    use jiff::Timestamp;
    let dir = TempDir::new();
    let jellyfin = MockServer::start(fake_jellyfin()).await;
    let model = MockServer::start(|_| {
        Reply::json(json!({"choices":[{"message":{"content": json!({"titles":[
        {"index":1,"seasons":[{"key":"winter","confidence":0.95}]},
        {"index":2,"seasons":[{"key":"winter","confidence":0.91}]},
        {"index":3,"seasons":[]}
    ]}).to_string()}}]}))
    })
    .await;
    let text = format!(
        r#"state_dir = {:?}
[jellyfin]
url = {:?}
libraries = ["Movies"]
[curator]
enabled = true
model = "local"
base_url = {:?}
[seasons]
enabled = true
min_items = 1
[[seasons.season]]
key = "winter"
name = "Winter"
window = "01-01..12-31"
include = ["Alpha"]
exclude = ["Bravo"]
"#,
        dir.path(),
        jellyfin.url(),
        model.url()
    );
    let app = App::new(
        Config::from_toml(&text, Path::new("test.toml")).expect("config"),
        Secret::new("key"),
        Secrets::default(),
    )
    .expect("app");
    app.state().save("verdicts.json",&json!({
        "schema":1,"model":"earlier","generated_at":"2026-12-01T01:00:00Z",
        "seasons":{"winter":[{"item":MOVIE_A,"confidence":0.56},{"item":MOVIE_C,"confidence":0.82}]}
    })).expect("prior scores");
    let execute = async |job: &str, dry: bool| {
        let started = Timestamp::now();
        let report = app
            .execute(app.job(job).expect("job"), dry, &Cancel::default())
            .await;
        assert!(report.errors.is_empty(), "{report}");
        app.record(&report, started, Trigger::Scheduled);
    };
    execute("curator.classify", true).await;
    execute("curator.classify", false).await;
    execute("seasons", true).await;
    let web = Web::new(&app, false).expect("web");
    let fetch = async || body(send(&web, Method::GET, "/api/curator").await).await;
    let preview = fetch().await;
    assert_eq!(
        preview["history"]["runs"][0]["scores"][0]["effect"]["dry_run"], true,
        "{preview}"
    );
    execute("seasons", false).await;
    let feed = fetch().await;
    let rows = &feed["history"]["runs"];
    assert_eq!(rows[1]["evaluated"], 3);
    assert_eq!(rows[0]["evaluated"], 0);
    assert!(rows[1]["scores"][0]["effect"].is_null());
    let scores = rows[0]["scores"].as_array().expect("scores");
    let score = |id: &str| scores.iter().find(|s| s["item"] == id).expect("title");
    assert_eq!(score(MOVIE_A)["before"], json!(0.56));
    assert_eq!(score(MOVIE_A)["effect"]["outcome"], "added");
    assert_eq!(score(MOVIE_A)["effect"]["rules"]["named"], true);
    assert_eq!(score(MOVIE_B)["effect"]["rules"]["excluded"], true);
    assert_eq!(score(MOVIE_B)["effect"]["outcome"], "outside");
    assert!(score(MOVIE_C)["after"].is_null());
    assert_eq!(score(MOVIE_C)["effect"]["dry_run"], false);
    let single = body(send(&web, Method::GET, &format!("/api/titles/{MOVIE_C}")).await).await;
    assert_eq!(
        single["decisions"]["runs"][0]["scores"]
            .as_array()
            .expect("scores")
            .len(),
        1
    );
}
