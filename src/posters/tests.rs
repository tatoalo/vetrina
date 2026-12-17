use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use super::pool::{Pool, Rules};
use super::store::{Entry, Rotation, Store};
use super::{Calendar, Title, plan, restore, rotate};
use crate::config::{Config, HttpConfig};
use crate::http::Http;
use crate::jellyfin::{Image, Mode, RemoteImage};
use crate::job::{Cancel, Context};
use crate::model::ItemId;
use crate::report::Report;
use crate::schedule::Timezone;
use crate::secret::Secrets;
use crate::state::StateStore;
use crate::testkit::{
    MOVIE_A, MOVIE_B, MOVIE_C, MockServer, Reply, SERIES_A, TempDir, client, fake_jellyfin,
};

fn candidate(
    url: &str,
    language: Option<&str>,
    size: (i32, i32),
    score: (f64, i32),
) -> RemoteImage {
    RemoteImage {
        url: url.into(),
        provider: Some("TheMovieDb".into()),
        thumbnail_url: None,
        width: Some(size.0),
        height: Some(size.1),
        language: language.map(str::to_owned),
        community_rating: Some(score.0),
        vote_count: Some(score.1),
    }
}

#[test]
fn pools_rank_by_language_then_weighted_score_and_rotate_past_jellyfins_pick() {
    let languages = ["en".to_owned(), String::new()];
    let rules = Rules {
        languages: &languages,
        min_width: 600,
        size: 6,
    };
    let mut no_width = candidate("no-width", Some("en"), (0, 1500), (9.0, 50));
    no_width.width = None;
    let candidates = vec![
        candidate("pick", Some("en"), (2000, 3000), (8.0, 5)),
        candidate("textless", Some(""), (2000, 3000), (9.0, 100)),
        candidate("french", Some("fr"), (2000, 3000), (10.0, 900)),
        candidate("liked", Some("en"), (1000, 1500), (5.25, 20)),
        candidate("narrow", Some("en"), (500, 750), (9.0, 100)),
        candidate("square", Some("en"), (2000, 2000), (9.0, 100)),
        no_width,
        candidate("tie-b", Some("EN-us"), (1000, 1500), (0.0, 0)),
        candidate("popular", Some("en"), (2000, 3000), (4.2, 1000)),
        candidate("tie-a", Some("en"), (1000, 1500), (0.0, 0)),
        candidate("liked", Some("en"), (1000, 1500), (5.25, 20)),
        candidate("unrated", None, (1000, 1500), (0.0, 0)),
    ];
    let pool = Pool::build(candidates, rules, Timestamp::UNIX_EPOCH);
    let urls: Vec<&str> = pool.posters.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(
        urls,
        ["liked", "popular", "pick", "tie-a", "tie-b", "textless"]
    );
    assert_eq!(pool.jellyfin_pick, Some(2));
    assert_eq!(pool.next(None).map(|p| p.url.as_str()), Some("tie-a"));
    assert_eq!(
        pool.next(Some("textless")).map(|p| p.url.as_str()),
        Some("liked")
    );
    assert_eq!(
        pool.next(Some("gone")).map(|p| p.url.as_str()),
        Some("liked")
    );

    let lonely = Pool::build(
        vec![candidate("only", Some("en"), (1000, 1500), (1.0, 1))],
        rules,
        Timestamp::UNIX_EPOCH,
    );
    assert_eq!(lonely.next(None), None);
}

fn title(id: u32, tag: Option<&str>, held: bool) -> Title {
    Title {
        id: ItemId::parse(&format!("{id:032x}")).expect("id"),
        label: format!("title {id}"),
        tag: tag.map(str::to_owned),
        held,
    }
}

#[test]
fn plan_orders_never_changed_first_then_oldest_and_respects_outside_changes() {
    let now: Timestamp = "2026-12-17T03:30:00Z".parse().expect("now");
    let days_ago = |days: i64| now - SignedDuration::from_hours(24 * days);
    let titles = [
        title(1, Some("t1"), false),
        title(2, Some("t2"), false),
        title(3, Some("t3"), false),
        title(4, Some("t4"), false),
        title(5, Some("t5-new"), false),
        title(6, Some("t6"), true),
        title(7, None, false),
        title(8, Some("t8"), false),
        title(9, Some("t9"), false),
        title(10, Some("t10"), false),
        title(11, Some("t11"), false),
    ];
    let entry = |days: i64, tag: Option<&str>| Entry {
        changed: Some(days_ago(days)),
        tag: tag.map(str::to_owned),
        url: Some("u".into()),
        ..Entry::default()
    };
    let mut rotation = Rotation::default();
    rotation.items.insert(titles[2].id, entry(10, Some("t3")));
    rotation.items.insert(titles[3].id, entry(6, Some("t4")));
    rotation.items.insert(titles[4].id, entry(30, Some("t5")));
    rotation
        .items
        .insert(titles[5].id, entry(30, Some("other")));
    rotation.items.insert(titles[7].id, entry(20, Some("t8")));
    rotation.items.insert(titles[8].id, entry(7, None));
    rotation.items.insert(
        titles[9].id,
        Entry {
            failed: Some(days_ago(2)),
            ..entry(30, Some("t10"))
        },
    );
    rotation.items.insert(
        titles[10].id,
        Entry {
            failed: Some(days_ago(9)),
            tag: Some("t11".into()),
            ..Entry::default()
        },
    );
    let calendar = Calendar {
        today: now.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        tz: jiff::tz::TimeZone::UTC,
    };
    let mut report = Report::new("posters", false);

    let (due, kept, noticed) = plan(&titles, &mut rotation, &calendar, now, 7, &mut report);

    let mut never = [0, 1];
    never.sort_by_key(|&index| super::spread(titles[index].id));
    assert_eq!(due[..2], never);
    assert_eq!(due[2..], [7, 2, 10, 8]);
    assert!(noticed);
    assert_eq!(kept, [titles[4].id]);
    assert_eq!(report.skipped, 2);
    assert_eq!(report.changes.len(), 1);
    assert_eq!(report.changes[0].action, "keep");
    assert_eq!(report.changes[0].item, Some(titles[4].id));
    let marked = &rotation.items[&titles[4].id];
    assert_eq!(
        (marked.kept, marked.tag.as_deref()),
        (Some(now), Some("t5-new"))
    );
    assert_eq!(rotation.items[&titles[8].id].tag.as_deref(), Some("t9"));
    assert_eq!(rotation.items[&titles[5].id].tag.as_deref(), Some("other"));

    let mut later = Report::new("posters", false);
    let (due, kept, _) = plan(&titles, &mut rotation, &calendar, now, 7, &mut later);
    assert!(kept.is_empty() && later.changes.is_empty(), "{later}");
    assert_eq!(later.skipped, 3);
    assert!(!due.contains(&4));
}

fn context(
    server: &MockServer,
    dir: &TempDir,
    jellyfin: crate::jellyfin::Client,
    dry_run: bool,
) -> Context {
    let toml = format!(
        "state_dir = {:?}\n[jellyfin]\nurl = {:?}\nlibraries = [\"Movies\", \"Shows\"]\n[posters]\nmax_per_run = 2\n",
        dir.path(),
        server.url()
    );
    Context {
        job: "posters",
        dry_run,
        config: Arc::new(Config::from_toml(&toml, Path::new("test.toml")).expect("config")),
        jellyfin,
        state: StateStore::open(dir.path()).expect("state"),
        http: Http::new(&HttpConfig::default()).expect("http"),
        secrets: Arc::new(Secrets::default()),
        now: Timezone::default().now(),
        cancel: Cancel::default(),
    }
}

fn original() -> Image {
    Image {
        content_type: "image/jpeg".into(),
        bytes: Bytes::from_static(b"original"),
    }
}

fn changed(url: &str, tag: &str) -> Entry {
    Entry {
        changed: Some("2026-01-01T00:00:00Z".parse().expect("timestamp")),
        tag: Some(tag.into()),
        url: Some(url.into()),
        ..Entry::default()
    }
}

fn days_ago(days: i64) -> Timestamp {
    Timestamp::now() - SignedDuration::from_hours(24 * days)
}

#[tokio::test]
async fn nothing_changes_without_a_restorable_original_and_lookups_stay_capped() {
    let fallback = fake_jellyfin();
    let server = MockServer::start(move |request| {
        let poster = |name: &str| {
            json!({ "Url": format!("https://example.org/{name}.jpg"), "ProviderName": "TheMovieDb",
                    "Width": 1000, "Height": 1500, "Language": "en", "CommunityRating": 5.0, "VoteCount": 10 })
        };
        if request.path.ends_with("/RemoteImages") {
            return Reply::json(json!({ "Images": [poster("a"), poster("b"), poster("c")], "TotalRecordCount": 3 }));
        }
        if request.path.ends_with("/Images/Primary") {
            return Reply::json(json!({ "not": "an image" }));
        }
        fallback(request)
    })
    .await;
    let dir = TempDir::new();
    let state = StateStore::open(dir.path()).expect("state");
    let store = Store::new(&state, true);
    let series = ItemId::parse(SERIES_A).expect("id");
    let gone = ItemId::parse("20000000000000000000000000000009").expect("id");
    let long_gone = ItemId::parse("2000000000000000000000000000000a").expect("id");
    let mut seeded = Rotation::default();
    seeded.items.insert(
        series,
        Entry {
            missing: Some(days_ago(5)),
            ..changed("https://example.org/a.jpg", "before")
        },
    );
    seeded
        .items
        .insert(gone, changed("https://example.org/b.jpg", "tag"));
    seeded.items.insert(
        long_gone,
        Entry {
            missing: Some(days_ago(31)),
            ..Entry::default()
        },
    );
    store.save_rotation(&seeded).expect("seed");
    for id in [series, gone, long_gone] {
        store.save_original(id, &original()).expect("seed original");
    }

    let live = context(
        &server,
        &dir,
        client(&server, &dir, Mode::Live).await,
        false,
    );
    let report = rotate(&live).await.expect("rotate");

    let requests = server.requests();
    assert!(
        requests.iter().all(|request| request.method == "GET"),
        "{report}"
    );
    let lookups = requests
        .iter()
        .filter(|r| r.path.ends_with("/RemoteImages"))
        .count();
    assert_eq!(lookups, 2);
    assert_eq!(report.errors.len(), 2, "{report}");
    assert!(
        report
            .errors
            .iter()
            .all(|error| error.contains("left alone"))
    );
    assert_eq!(report.changes.len(), 1);
    assert_eq!(report.changes[0].action, "keep");
    assert_eq!(store.original_ids().expect("originals"), [gone]);
    let saved = store.rotation().expect("rotation");
    assert!(saved.items[&series].kept.is_some() && saved.items[&series].missing.is_none());
    assert!(saved.items[&gone].missing.is_some());
    assert!(!saved.items.contains_key(&long_gone));
    let failed: Vec<ItemId> = saved
        .items
        .iter()
        .filter(|(_, entry)| entry.failed.is_some() && entry.tag.as_deref() == Some("tag"))
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(failed.len(), 2);

    let before = std::fs::read(dir.path().join("posters/state.json")).expect("state file");
    let seen = server.requests().len();
    let dry = context(
        &server,
        &dir,
        client(&server, &dir, Mode::DryRun).await,
        true,
    );
    let report = rotate(&dry).await.expect("dry rotate");
    assert!(report.changes.is_empty(), "{report}");
    assert_eq!(report.errors.len(), 1, "{report}");
    let requests = server.requests().split_off(seen);
    assert!(requests.iter().all(|request| request.method == "GET"));
    let looked_up: Vec<&str> = requests
        .iter()
        .filter(|r| r.path.ends_with("/RemoteImages"))
        .map(|r| r.path.as_str())
        .collect();
    let [path] = looked_up[..] else {
        panic!("one lookup expected: {looked_up:?}");
    };
    assert!(failed.iter().all(|id| !path.contains(&id.to_string())));
    let after = std::fs::read(dir.path().join("posters/state.json")).expect("state file");
    assert_eq!(before, after);
}

#[tokio::test]
async fn restore_leaves_posters_changed_by_hand_and_survives_a_corrupt_state() {
    let server = MockServer::start(fake_jellyfin()).await;
    let dir = TempDir::new();
    let state = StateStore::open(dir.path()).expect("state");
    let store = Store::new(&state, true);
    let [rotated, by_hand, failed, kept] =
        [MOVIE_A, MOVIE_B, MOVIE_C, SERIES_A].map(|id| ItemId::parse(id).expect("id"));
    let mut seeded = Rotation::default();
    seeded.items.insert(rotated, changed("u", "tag"));
    seeded.items.insert(by_hand, changed("u", "vetrina"));
    seeded.items.insert(
        failed,
        Entry {
            failed: Some(days_ago(1)),
            tag: Some("tag".into()),
            ..Entry::default()
        },
    );
    seeded.items.insert(
        kept,
        Entry {
            kept: Some(days_ago(1)),
            ..changed("u", "tag")
        },
    );
    store.save_rotation(&seeded).expect("seed");
    store
        .save_original(rotated, &original())
        .expect("seed original");
    store
        .save_original(by_hand, &original())
        .expect("seed original");
    let uploads = || -> Vec<String> {
        server
            .requests()
            .into_iter()
            .filter(|request| request.method == "POST")
            .map(|request| request.path)
            .collect()
    };

    let live = context(
        &server,
        &dir,
        client(&server, &dir, Mode::Live).await,
        false,
    );
    let report = restore(&live).await.expect("restore");
    assert!(report.is_ok(), "{report}");
    let actions: Vec<(&str, Option<ItemId>)> = report
        .changes
        .iter()
        .map(|change| (change.action, change.item))
        .collect();
    assert_eq!(
        actions,
        [("restore", Some(rotated)), ("keep", Some(by_hand))]
    );
    assert_eq!(uploads(), [format!("/Items/{rotated}/Images/Primary")]);
    assert!(store.original_ids().expect("originals").is_empty());
    assert!(store.rotation().expect("rotation").items.is_empty());

    store.save_original(failed, &original()).expect("original");
    std::fs::write(dir.path().join("posters/state.json"), b"{").expect("corrupt state");
    let report = restore(&live).await.expect("restore");
    assert!(report.is_ok(), "{report}");
    assert_eq!(report.changes.len(), 1);
    assert_eq!(report.changes[0].item, Some(failed));
    assert_eq!(uploads().len(), 2);
    assert!(store.original_ids().expect("originals").is_empty());
}
