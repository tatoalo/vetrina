use std::path::Path;

use hyper::header::{
    ALLOW, CACHE_CONTROL, CONTENT_SECURITY_POLICY, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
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
