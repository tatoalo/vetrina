use std::path::Path;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::plan::{Calendar, Outlook, choose, plan, spread};
use super::pool::{Pool, Poster, Ranking, Rules, Shown, Sorting};
use super::print::{Print, painted};
use super::store::{Content, Entry, Pools, Rotation, Store};
use super::{Title, added, likeness, restore, rotate};
use crate::config::{Config, HttpConfig};
use crate::http::Http;
use crate::jellyfin::{Image, Mode, RemoteImage};
use crate::job::{Cancel, Context};
use crate::model::ItemId;
use crate::schedule::Timezone;
use crate::secret::Secrets;
use crate::state::StateStore;
use crate::testkit::{
    MOVIE_A, MOVIE_B, MOVIE_C, MockServer, Reply, SERIES_A, SHOWS, TempDir, client, fake_jellyfin,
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

fn build(candidates: Vec<RemoteImage>, rules: Rules<'_>) -> Pool {
    let ranking = Ranking::of(candidates, rules);
    let mut sorting = Sorting::new(&ranking);
    for poster in ranking.posters {
        if sorting.wants(&poster) {
            sorting.offer(poster, None);
        }
    }
    sorting.finish(Timestamp::UNIX_EPOCH, None)
}

#[test]
fn pools_filter_and_rank_candidates_and_rotate_past_jellyfins_pick() {
    let languages = ["en".to_owned(), String::new()];
    let rules = Rules {
        languages: &languages,
        priority: &[],
        min_width: 600,
        size: 6,
        amp: false,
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
    let pool = build(candidates, rules);
    let urls: Vec<&str> = pool.posters.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(
        urls,
        ["liked", "popular", "textless", "pick", "tie-b", "tie-a"]
    );
    assert_eq!(pool.jellyfin_pick, Some(3));
    assert_eq!(
        pool.choose(None, None).map(|p| p.url.as_str()),
        Some("tie-b")
    );
    assert_eq!(
        pool.choose(Some("tie-a"), None).map(|p| p.url.as_str()),
        Some("liked")
    );
    assert_eq!(
        pool.choose(Some("gone"), None).map(|p| p.url.as_str()),
        Some("liked")
    );

    let lonely = build(
        vec![candidate("only", Some("en"), (1000, 1500), (1.0, 1))],
        rules,
    );
    assert_eq!(lonely.choose(None, None), None);
    assert_eq!(lonely.choose(Some("only"), None), None);
    let withdrawn = Some("vetrina:withdrawn");
    assert_eq!(
        lonely.choose(withdrawn, None).map(|p| p.url.as_str()),
        Some("only")
    );
}

#[test]
fn pools_mix_providers_in_turns_and_share_the_first_two_languages_three_to_one() {
    let languages = ["en".to_owned(), String::new(), "it".to_owned()];
    let rules = Rules {
        languages: &languages,
        priority: &[],
        min_width: 600,
        size: 10,
        amp: false,
    };
    let image =
        |url: &str, language: &str, provider: &str, rating: Option<f64>, votes: Option<i32>| {
            RemoteImage {
                provider: Some(provider.into()),
                community_rating: rating,
                vote_count: votes,
                ..candidate(url, Some(language), (1000, 1500), (0.0, 0))
            }
        };
    let mut small = image("tvdb-small", "it", "TheTVDB", None, None);
    small.width = Some(680);
    small.height = Some(1000);
    let candidates = vec![
        image("it-tmdb-1", "it", "TheMovieDb", Some(6.0), Some(4)),
        small,
        image("en-tmdb-low", "en", "TheMovieDb", Some(9.0), Some(1)),
        image("en-fanart-few", "en", "Fanart", Some(3.0), None),
        image("en-tmdb-high", "en", "TheMovieDb", Some(7.0), Some(40)),
        image("tl-tmdb", "", "TheMovieDb", Some(8.0), Some(10)),
        image("en-fanart-many", "en", "Fanart", Some(12.0), None),
        image("tl-fanart-1", "", "Fanart", None, None),
        image("en-tmdb-mid", "en", "TheMovieDb", Some(6.0), Some(20)),
        image("it-tvdb-big", "it", "TheTVDB", None, None),
        image("tl-fanart-2", "", "Fanart", Some(2.0), None),
        image("it-tmdb-2", "it", "TheMovieDb", Some(6.0), Some(4)),
    ];
    let pool = build(candidates, rules);
    let urls: Vec<&str> = pool.posters.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(
        urls,
        [
            "en-tmdb-high",
            "en-fanart-many",
            "en-tmdb-mid",
            "tl-fanart-2",
            "en-fanart-few",
            "en-tmdb-low",
            "tl-tmdb",
            "tl-fanart-1",
            "it-tmdb-1",
            "it-tvdb-big",
        ]
    );
}

fn art(seed: u64) -> Print {
    Print::of_rgb(200, 300, &painted(seed, 200, 300)).expect("print")
}

#[test]
fn look_alikes_keep_the_largest_poster_and_the_rest_go_aside() {
    let languages = ["en".to_owned()];
    let rules = Rules {
        languages: &languages,
        priority: &[],
        min_width: 600,
        size: 2,
        amp: false,
    };
    let candidates = vec![
        candidate("small-a", Some("en"), (1000, 1500), (9.0, 100)),
        candidate("other-b", Some("en"), (1000, 1500), (8.0, 100)),
        candidate("large-a", Some("en"), (2000, 3000), (7.0, 100)),
        candidate("other-c", Some("en"), (1000, 1500), (6.0, 100)),
        candidate("tie-a", Some("en"), (2000, 3000), (5.0, 100)),
        candidate("large-c", Some("en"), (2000, 3000), (4.0, 100)),
    ];
    let prints = [
        ("small-a", 1),
        ("other-b", 2),
        ("large-a", 1),
        ("other-c", 3),
        ("tie-a", 1),
        ("large-c", 3),
    ];
    let ranking = Ranking::of(candidates, rules);
    let mut sorting = Sorting::new(&ranking);
    let mut examined = Vec::new();
    for poster in ranking.posters {
        if sorting.wants(&poster) {
            let seed = prints
                .iter()
                .find(|(url, _)| *url == poster.url)
                .expect("seed")
                .1;
            examined.push(poster.url.clone());
            sorting.offer(poster, Some(art(seed)));
        }
    }
    let pool = sorting.finish(Timestamp::UNIX_EPOCH, None);
    assert_eq!(
        examined,
        ["small-a", "other-b", "large-a", "tie-a", "large-c"]
    );
    let kept: Vec<&str> = pool.posters.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(kept, ["large-a", "other-b"]);
    let aside: Vec<(&str, &str)> = pool
        .aside
        .iter()
        .map(|aside| (aside.poster.url.as_str(), aside.alike.as_str()))
        .collect();
    assert_eq!(aside, [("small-a", "large-a"), ("tie-a", "large-a")]);
    assert!(pool.aside.iter().all(|aside| Print::alike(aside.distance)));
    assert_eq!(pool.jellyfin_pick, Some(0));
    assert_eq!(pool.examined, 5);
}

#[test]
fn the_preferred_provider_wins_an_equal_copy_even_on_a_later_turn() {
    let rules = Rules {
        languages: &["en".into()],
        priority: &["TheMovieDb".into(), "Fanart".into()],
        min_width: 600,
        size: 2,
        amp: false,
    };
    let mut fanart = candidate("fan", Some("en"), (1000, 1500), (8.0, 10));
    fanart.provider = Some("Fanart".into());
    let ranking = Ranking::of(
        vec![
            candidate("first", Some("en"), (1000, 1500), (9.0, 10)),
            candidate("tmdb", Some("en"), (1000, 1500), (7.0, 10)),
            fanart,
        ],
        rules,
    );
    let mut sorting = Sorting::new(&ranking);
    for poster in ranking.posters {
        assert!(sorting.wants(&poster));
        let seed = if poster.url == "first" { 1 } else { 2 };
        sorting.offer(poster, Some(art(seed)));
    }
    let pool = sorting.finish(Timestamp::UNIX_EPOCH, None);
    assert_eq!(pool.aside[0].poster.url, "fan");
    assert_eq!(pool.aside[0].alike, "tmdb");
    assert_eq!(pool.choose(None, None).unwrap().url, "tmdb");
    assert_eq!(
        pool.choose(None, pool.print_of("fan")).unwrap().url,
        "first"
    );
}

#[test]
fn a_wide_poster_wins_its_look_alikes_and_then_the_language_order() {
    let languages = ["en".to_owned(), "it".to_owned()];
    let rules = Rules {
        languages: &languages,
        priority: &[],
        min_width: 600,
        size: 2,
        amp: false,
    };
    let candidates = vec![
        candidate("it-a", Some("it"), (2000, 3000), (9.0, 100)),
        candidate("en-a", Some("en"), (1000, 1500), (1.0, 100)),
        candidate("narrow-en-b", Some("en"), (800, 1200), (9.0, 100)),
        candidate("it-b", Some("it"), (1000, 1500), (8.0, 100)),
    ];
    let ranking = Ranking::of(candidates, rules);
    let mut sorting = Sorting::new(&ranking);
    for poster in ranking.posters {
        let seed = if poster.url.ends_with('a') { 1 } else { 2 };
        assert!(sorting.wants(&poster));
        sorting.offer(poster, Some(art(seed)));
    }
    let pool = sorting.finish(Timestamp::UNIX_EPOCH, None);
    let kept: Vec<&str> = pool.posters.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(kept, ["it-b", "en-a"]);
    let aside: Vec<(&str, &str)> = pool
        .aside
        .iter()
        .map(|aside| (aside.poster.url.as_str(), aside.alike.as_str()))
        .collect();
    assert_eq!(aside, [("it-a", "en-a"), ("narrow-en-b", "it-b")]);
    assert!(pool.aside.iter().all(|aside| aside.poster.print.is_none()));
    assert_eq!(pool.jellyfin_pick, Some(1));
    assert_eq!(pool.print_of("it-a"), pool.print_of("en-a"));
}

#[test]
fn the_next_poster_passes_over_one_that_looks_like_the_one_on_display() {
    let languages = ["en".to_owned()];
    let rules = Rules {
        languages: &languages,
        priority: &[],
        min_width: 600,
        size: 3,
        amp: false,
    };
    let candidates = vec![
        candidate("a", Some("en"), (1000, 1500), (9.0, 100)),
        candidate("b", Some("en"), (1000, 1500), (8.0, 100)),
        candidate("c", Some("en"), (1000, 1500), (7.0, 100)),
    ];
    let ranking = Ranking::of(candidates, rules);
    let mut sorting = Sorting::new(&ranking);
    for (poster, seed) in ranking.posters.into_iter().zip([1, 2, 3]) {
        sorting.offer(poster, Some(art(seed)));
    }
    let shown = Shown {
        tag: "original".into(),
        print: Print::of_rgb(90, 128, &painted(1, 90, 128)).expect("print"),
    };
    let mut pool = sorting.finish(Timestamp::UNIX_EPOCH, Some(shown));
    pool.jellyfin_pick = None;
    let url = |poster: Option<&Poster>| poster.map(|poster| poster.url.clone());
    let set = |hours: i64| Entry {
        changed: Some(Timestamp::UNIX_EPOCH + SignedDuration::from_hours(hours)),
        url: Some("c".into()),
        ..Entry::default()
    };

    assert_eq!(url(choose(&pool, None, Some("original"))), Some("b".into()));
    assert_eq!(url(choose(&pool, None, Some("by hand"))), Some("a".into()));
    assert_eq!(
        url(choose(&pool, Some(&set(-1)), Some("original"))),
        Some("b".into())
    );
    assert_eq!(
        url(choose(&pool, Some(&set(1)), Some("original"))),
        Some("a".into())
    );
    assert_eq!(
        url(pool.choose(Some("a"), pool.print_of("b"))),
        Some("c".into())
    );
    pool.posters.truncate(2);
    assert_eq!(url(pool.choose(Some("b"), pool.print_of("a"))), None);

    let mut local = pool.posters[0].clone();
    local.url = "vetrina:local".into();
    local.print = Some(Print::of_rgb(90, 128, &painted(1, 90, 128)).unwrap());
    pool.posters.insert(1, local);
    assert_eq!(
        url(pool.choose(Some("a"), pool.print_of("a"))),
        Some("b".into())
    );
    pool.posters.truncate(2);
    assert!(
        pool.choose(Some("vetrina:local"), pool.print_of("vetrina:local"))
            .is_none()
    );
}

fn title(id: u32, tag: Option<&str>, held: bool) -> Title {
    Title {
        id: ItemId::parse(&format!("{id:032x}")).expect("id"),
        label: format!("title {id}"),
        name: format!("title {id}"),
        original_title: None,
        tag: tag.map(str::to_owned),
        blur: None,
        held,
    }
}

#[test]
fn blur_hashes_tell_look_alike_posters_from_different_ones() {
    let pairs = [
        (
            "d25ENr$*0#Nds;ofWqaf9uNH-UxGkCjZoKofI;f6oJWW",
            "d25ENr$*0#Nds;ofWqaf9uNH-UxGkCjZoKofI;f6oJWW",
            true,
        ),
        (
            "dB8|V5IBM}~U^hw|My?Fadt7M|xZT1M{tQNJ57ozt6E2",
            "dB8:;cIBM}~B^hxHM|?FjEt7M|xZT1M{tQNJ57ozt6E3",
            true,
        ),
        (
            "dF8qgS%N0L9G?cxZE3E1RhoHxtRitTf,aKsls%aeV[t7",
            "dJ9*G,%O0K9aocs.W@M{9ZR*-oxYWBR-oc%NR3j@oead",
            true,
        ),
        (
            "dB8;riV@jZMx%zRQxZRjM|ofRjtQ9GofR+xu01bHofof",
            "dTBgMJofM{WBIURjxuWBj[jtWBofxvofNGt700WBxufQ",
            true,
        ),
        (
            "dJGlk-WY1Q.TB@t8.8Nex^xvrpW:?Ht8t6xu4ms.tRRi",
            "dQF6nf$I0LPXGKR;wgoh0:OYxurD^+xuM{R+w}ogb_OZ",
            false,
        ),
        (
            "d68pDX}?1IRk}Yn+J8of58I;$%xZACS|oxjG5S9^9vNa",
            "dA9P[$bc0fi^Xnt8aJM{AH%LnOM{-:bINGRjWpof-UIp",
            false,
        ),
        (
            "dEBDA]?v~V?arVQ-DjD*oZ%LK6XT^hjFw^sms8aKw[oJ",
            "d~KA{Ct7Mxs.~qoLRPoKx]aej[juWCWBt7oft7e:ofoL",
            false,
        ),
        (
            "LEHV6nWB2yk8pyo0adR*.7kCMdnj",
            "d25ENr$*0#Nds;ofWqaf9uNH-UxGkCjZoKofI;f6oJWW",
            false,
        ),
        (
            "d25ENr$*0#Nds;ofWqaf9uNH",
            "d25ENr$*0#Nds;ofWqaf9uNH",
            false,
        ),
    ];
    for (current, new, alike) in pairs {
        assert_eq!(likeness::alike(current, new), alike, "{current} / {new}");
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
            ..Entry::default()
        },
    );
    let calendar = Calendar {
        today: now.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        tz: jiff::tz::TimeZone::UTC,
    };
    let planned = plan(&titles, &rotation, &calendar, 7);
    let due = planned.due;

    let mut never = [0, 1];
    never.sort_by_key(|&index| spread(titles[index].id));
    assert_eq!(due[..2], never);
    assert_eq!(due[2..], [7, 2, 10]);
    assert_eq!(planned.skipped, 4);
}

#[test]
fn the_forecasts_first_night_is_the_head_of_the_plan() {
    let now: Timestamp = "2026-12-17T03:30:00Z".parse().expect("now");
    let day = SignedDuration::from_hours(24);
    let titles: Vec<Title> = (1..=9)
        .map(|id| title(id, Some(&format!("t{id}")), id == 9))
        .collect();
    let mut rotation = Rotation::default();
    rotation.items.insert(
        titles[0].id,
        Entry {
            changed: Some(now - day * 30),
            tag: Some("t1".into()),
            ..Entry::default()
        },
    );
    rotation.items.insert(
        titles[1].id,
        Entry {
            changed: Some(now - day),
            tag: Some("t2".into()),
            ..Entry::default()
        },
    );
    let tz = jiff::tz::TimeZone::UTC;
    let pools = std::collections::BTreeMap::new();
    let outlook = Outlook {
        titles: &titles,
        rotation: &rotation,
        pools: &pools,
        tz: &tz,
        cooldown_days: 7,
        refresh_days: 30,
        budget: 3,
    };

    let nights = outlook.forecast(&[now, now + day, now + day * 2]);
    let due = plan(&titles, &rotation, &Calendar::on(now, &tz), 7).due;

    let picked = |night: usize| -> Vec<usize> {
        nights[night]
            .picks
            .iter()
            .map(|(index, _)| *index)
            .collect()
    };
    assert_eq!(due.len(), 7);
    assert_eq!(picked(0), due[..3]);
    assert_eq!((nights[0].changes, nights[0].waiting), (3, 4));
    assert_eq!(picked(1), due[3..6]);
    assert_eq!((nights[2].changes, nights[2].waiting), (1, 0));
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
        trigger: crate::journal::Trigger::Manual,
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
    let dir = TempDir::new();
    let state_file = dir.path().join("posters/state.json");
    let downloads = Arc::new(Mutex::new((0, None)));
    let server_downloads = Arc::clone(&downloads);
    let stop = Cancel::default();
    let server_stop = stop.clone();
    let fallback = fake_jellyfin();
    let server = MockServer::start(move |request| {
        let Ok(mut downloads) = server_downloads.lock() else {
            return Reply::status(500);
        };
        let version: u32 = downloads.0;
        let poster = |name: &str| {
            json!({ "Url": format!("https://example.org/{name}.jpg"), "ProviderName": "TheMovieDb",
                    "Width": 1000, "Height": 1500, "Language": "en", "CommunityRating": 5.0, "VoteCount": 10 })
        };
        if request.path.ends_with("/RemoteImages") {
            return Reply::json(json!({ "Images": [poster("a"), poster("b"), poster("c")], "TotalRecordCount": 3 }));
        }
        if request.method == "GET" && request.path == format!("/Items/{SERIES_A}/Images/Primary") {
            return Reply::json(json!({ "not": "an image", "version": version }));
        }
        if request.path.ends_with("/Images/Primary") {
            return Reply::json(json!({ "not": "an image" }));
        }
        if request.path == "/Items"
            && (request.param("parentId").as_deref() == Some(SHOWS)
                || request.param("ids").is_some_and(|ids| ids.contains(SERIES_A)))
        {
            let tag = if version == 0 { "tag".to_owned() } else { format!("tag-{version}") };
            let items: Vec<Value> = request
                .param("startIndex")
                .is_none_or(|start| start == "0")
                .then(|| {
                    json!({ "Id": SERIES_A, "Name": "Delta", "Type": "Series", "Path": "/media/shows/Delta",
                            "DateCreated": "2026-12-17T11:05:10.0456011Z", "ImageTags": { "Primary": &tag },
                            "ImageBlurHashes": { "Primary": { tag.clone(): "d25ENr$*0#Nds;ofWqaf9uNH-UxGkCjZoKofI;f6oJWW" } } })
                })
                .into_iter()
                .collect();
            return Reply::json(json!({ "Items": items, "TotalRecordCount": 0, "StartIndex": 0 }));
        }
        if request.path == format!("/Items/{SERIES_A}/RemoteImages/Download") {
            downloads.1 = std::fs::read(&state_file).ok();
            downloads.0 += 1;
            server_stop.cancel();
        }
        fallback(request)
    })
    .await;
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
            content: Some(Content::of(
                json!({ "not": "an image", "version": 0 })
                    .to_string()
                    .as_bytes(),
            )),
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
    assert!(report.changes.is_empty(), "{report}");
    assert_eq!(store.original_ids().expect("originals"), [series, gone]);
    let saved = store.rotation().expect("rotation");
    let entry = &saved.items[&series];
    assert_eq!(
        (entry.kept, entry.missing, entry.tag.as_deref()),
        (None, None, Some("tag"))
    );
    assert!(saved.items[&gone].missing.is_some());
    assert!(!saved.items.contains_key(&long_gone));
    let failed: Vec<ItemId> = saved
        .items
        .iter()
        .filter(|(_, entry)| entry.failed.is_some() && entry.tag.is_none())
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
    let rotated: Vec<(&str, Option<ItemId>)> = report
        .changes
        .iter()
        .map(|change| (change.action, change.item))
        .collect();
    assert_eq!(rotated, [("rotate", Some(series))], "{report}");
    assert_eq!(report.errors.len(), 1, "{report}");
    let requests = server.requests().split_off(seen);
    assert!(requests.iter().all(|request| request.method == "GET"));
    let looked_up: Vec<&str> = requests
        .iter()
        .filter(|r| r.path.ends_with("/RemoteImages"))
        .map(|r| r.path.as_str())
        .collect();
    assert_eq!(looked_up.len(), 2);
    assert!(
        failed
            .iter()
            .all(|id| { looked_up.iter().all(|path| !path.contains(&id.to_string())) })
    );
    let after = std::fs::read(dir.path().join("posters/state.json")).expect("state file");
    assert_eq!(before, after);

    let stoppable = Context {
        cancel: stop,
        ..context(
            &server,
            &dir,
            client(&server, &dir, Mode::Live).await,
            false,
        )
    };
    let report = rotate(&stoppable).await.expect("rotate again");
    assert_eq!(report.changes.len(), 1, "{report}");
    assert_eq!(report.changes[0].item, Some(series));
    assert_eq!(downloads.lock().expect("downloads").0, 1);
    let crashed = downloads
        .lock()
        .expect("downloads")
        .1
        .take()
        .expect("state at the download");
    std::fs::write(dir.path().join("posters/state.json"), crashed).expect("crash");
    let report = rotate(&live).await.expect("rotate after a crash");
    assert!(
        report
            .changes
            .iter()
            .all(|change| change.action == "rotate"),
        "{report}"
    );
    let report = restore(&live).await.expect("restore");
    assert!(
        report
            .changes
            .iter()
            .any(|change| change.action == "restore" && change.item == Some(series)),
        "{report}"
    );
}

#[tokio::test]
async fn restore_leaves_posters_changed_by_hand_and_survives_a_corrupt_state() {
    let fallback = fake_jellyfin();
    let server = MockServer::start(move |request| {
        if request.method == "GET" && request.path == format!("/Items/{MOVIE_B}/Images/Primary") {
            return Reply::json(json!("hand"));
        }
        if request.method == "GET" && request.path == format!("/Items/{MOVIE_C}/Images/Primary") {
            return Reply::json(json!("vetrina"));
        }
        fallback(request)
    })
    .await;
    let dir = TempDir::new();
    let state = StateStore::open(dir.path()).expect("state");
    let store = Store::new(&state, true);
    let [rotated, by_hand, touched, unknown] =
        [MOVIE_A, MOVIE_B, MOVIE_C, SERIES_A].map(|id| ItemId::parse(id).expect("id"));
    let ours = Some(Content::of(json!("vetrina").to_string().as_bytes()));
    let mut seeded = Rotation::default();
    seeded.items.insert(rotated, changed("u", "tag"));
    seeded.items.insert(
        by_hand,
        Entry {
            content: ours,
            ..changed("u", "ours")
        },
    );
    seeded.items.insert(
        touched,
        Entry {
            content: ours,
            ..changed("u", "ours")
        },
    );
    seeded.items.insert(
        unknown,
        Entry {
            kept: Some(days_ago(1)),
            ..changed("u", "ours")
        },
    );
    store.save_rotation(&seeded).expect("seed");
    for id in [rotated, by_hand, touched, unknown] {
        store.save_original(id, &original()).expect("seed original");
    }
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
    let actions: Vec<(&str, Option<ItemId>)> = report
        .changes
        .iter()
        .map(|change| (change.action, change.item))
        .collect();
    assert_eq!(
        actions,
        [
            ("restore", Some(rotated)),
            ("keep", Some(by_hand)),
            ("restore", Some(touched))
        ]
    );
    assert_eq!(report.errors.len(), 1, "{report}");
    assert!(report.errors[0].contains("no record"), "{report}");
    assert_eq!(
        uploads(),
        [rotated, touched].map(|id| format!("/Items/{id}/Images/Primary"))
    );
    assert_eq!(store.original_ids().expect("originals"), [unknown]);
    let left: Vec<ItemId> = store
        .rotation()
        .expect("rotation")
        .items
        .into_keys()
        .collect();
    assert_eq!(left, [unknown]);

    store.save_original(rotated, &original()).expect("original");
    std::fs::write(dir.path().join("posters/state.json"), b"{").expect("corrupt state");
    let report = restore(&live).await.expect("restore");
    assert!(report.is_ok(), "{report}");
    assert_eq!(report.changes.len(), 2);
    assert_eq!(uploads().len(), 4);
    assert!(store.original_ids().expect("originals").is_empty());
}

#[test]
fn priority_changes_the_first_turn_without_overriding_language_or_quality() {
    let mut list = Vec::new();
    for (provider, lang) in [
        ("TheMovieDb", "en"),
        ("TheMovieDb", "en"),
        ("Fanart", "en"),
        ("MoviePosterDB", "en"),
        ("Other", "it"),
    ] {
        let mut item = candidate(
            &format!("p{}", list.len()),
            Some(lang),
            (900, 1350),
            (8.0, 12),
        );
        item.provider = Some(provider.into());
        list.push(item);
    }
    let base = super::Config {
        languages: vec!["en".into(), "it".into()],
        ..Default::default()
    };
    let preferred = super::Config {
        provider_priority: vec!["Other".into(), "movieposterdb".into(), "Fanart".into()],
        ..base.clone()
    };
    assert_ne!(
        super::rules(&base).fingerprint(),
        super::rules(&preferred).fingerprint()
    );
    let pool = build(list, super::rules(&preferred));
    assert_eq!(
        pool.choose(None, None).expect("first").provider,
        "MoviePosterDB"
    );
    assert_eq!(
        pool.posters
            .iter()
            .map(|p| p.provider.as_str())
            .collect::<Vec<_>>(),
        [
            "MoviePosterDB",
            "Fanart",
            "TheMovieDb",
            "Other",
            "TheMovieDb"
        ]
    );
}

#[test]
fn alternative_movie_posters_changes_the_pool_fingerprint_only_when_on() {
    let dir = TempDir::new();
    let state = StateStore::open(dir.path()).expect("state");
    let off = super::Config::default();
    assert_eq!(
        super::rules(&off).fingerprint(),
        r#"mix3|thumbs|alike|["Fanart"]|en,|600|8"#
    );
    state
        .save(
            super::SOURCES_FILE,
            &json!({"alternativemovieposters": true}),
        )
        .expect("sources");
    let on = super::effective(&off, &state).expect("effective");
    assert!(on.alternativemovieposters.enabled);
    assert_ne!(
        super::rules(&on).fingerprint(),
        super::rules(&off).fingerprint()
    );
}

#[tokio::test]
async fn poster_lookup_merges_alternative_movie_posters_with_jellyfins_remote_images() {
    use super::amp;
    use super::prints::Prints;

    let fallback = fake_jellyfin();
    let server = MockServer::start(move |request| {
        if request.path.ends_with("/RemoteImages") {
            return Reply::json(json!({
                "Images": [{
                    "Url": "https://art.invalid/jellyfin.jpg",
                    "ProviderName": "Fanart",
                    "Width": 1000,
                    "Height": 1500,
                    "Language": "en",
                    "CommunityRating": 8.0,
                    "VoteCount": 10
                }],
                "TotalRecordCount": 1
            }));
        }
        fallback(request)
    })
    .await;
    let archive = MockServer::start(|request| {
        assert_eq!(request.param("s").as_deref(), Some("Alpha"));
        Reply::html(
            r#"<div id="posts-container" data-pages="1">
                <div id="post-1">
                    <img width="700" height="1050" src="https://art.invalid/amp.jpg" class="attachment-full wp-post-image" />
                    <h2 class="entry-title"><a href="https://alternativemovieposters.com/amp/alpha-by-artist/">Alpha by Artist</a></h2>
                </div>
            </div>"#,
        )
    })
    .await;
    let dir = TempDir::new();
    let ctx = context(
        &server,
        &dir,
        client(&server, &dir, Mode::Live).await,
        false,
    );
    let movie = Title {
        id: ItemId::parse(MOVIE_A).expect("id"),
        label: "Alpha".into(),
        name: "Alpha".into(),
        original_title: None,
        tag: None,
        blur: None,
        held: false,
    };
    let store = Store::new(ctx.state(), true);
    let mut prints = Prints::open(&store);
    let source = amp::Source::at(crate::remote::client().expect("client"), archive.url(), 3);
    let mut report = ctx.report();
    let config = &ctx.config().posters;
    let pool = super::build(
        ctx.jellyfin(),
        Some(&source),
        &mut prints,
        super::rules(config),
        &movie,
        ctx.now().timestamp(),
        &mut report,
    )
    .await
    .expect("pool");
    let providers: Vec<&str> = pool.posters.iter().map(|p| p.provider.as_str()).collect();
    assert!(providers.contains(&"Fanart"), "{providers:?}");
    assert!(providers.contains(&amp::PROVIDER), "{providers:?} {report}");
    assert!(
        pool.posters
            .iter()
            .any(|p| p.url == "https://art.invalid/amp.jpg" && p.language == "en")
    );
    assert!(report.errors.is_empty(), "{report}");
}

#[tokio::test]
async fn rotation_uploads_a_generated_poster_only_once_and_preserves_remote_cache() {
    use super::{generated, store::fnv};
    let dir = TempDir::new();
    let fallback = fake_jellyfin();
    let server = MockServer::start(move |request| {
        if request.path.ends_with("/RemoteImages") {
            return Reply::json(json!({"Images":[],"TotalRecordCount":0}));
        }
        fallback(request)
    })
    .await;
    let ctx = context(
        &server,
        &dir,
        client(&server, &dir, Mode::Live).await,
        false,
    );
    let id = ItemId::parse(MOVIE_A).expect("id");
    let store = Store::new(ctx.state(), true);
    store.save_original(id, &original()).expect("original");
    let bytes = crate::picture::Picture::blank(400, 600)
        .encode_jpeg(90)
        .expect("jpeg");
    let print = generated::Print {
        fingerprint: None,
        key: format!("{:016x}", fnv(&bytes)),
        model: "test".into(),
        width: 400,
        height: 600,
        created: Timestamp::now(),
    };
    ctx.state()
        .save_bytes(&print.path(id), &bytes)
        .expect("local");
    let mut art = generated::Artwork::default();
    super::refresh_all(
        ctx.jellyfin(),
        ctx.state(),
        &ctx.config().posters,
        true,
        &mut ctx.report(),
        |_, _, _| {},
        || false,
    )
    .await
    .expect("refresh");
    assert!(rotate(&ctx).await.expect("rotation").changes.is_empty());
    art.insert(id, Some(print.clone()));
    ctx.state().save(generated::FILE, &art).expect("metadata");
    let report = rotate(&ctx).await.expect("rotation");
    assert_eq!(report.changes.len(), 1, "{report}");
    assert_eq!(
        report.changes[0].swap.as_ref().expect("swap").to,
        print.url(id)
    );
    let remote = &store.pools().expect("pools").items[&id];
    assert!(remote.posters.is_empty());
    let merged = generated::merge(&art, id, remote).expect("local pool");
    assert!(merged.choose(Some(&print.url(id)), None).is_none());
    assert_eq!(
        server
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path == format!("/Items/{MOVIE_A}/Images/Primary"))
            .count(),
        1
    );
    assert!(
        server
            .requests()
            .iter()
            .all(|r| !r.path.ends_with("/RemoteImages/Download"))
    );
    assert_eq!(
        store.load_original(id).expect("read").expect("saved").bytes,
        original().bytes
    );
}

#[tokio::test]
async fn failed_generation_reserves_the_attempt_before_model_calls_and_obeys_the_budget() {
    use super::{generate, generated};
    let dir = TempDir::new();
    let jellyfin = MockServer::start(fake_jellyfin()).await;
    let id = ItemId::parse(MOVIE_A).expect("id");
    let state = StateStore::open(dir.path()).expect("store");
    let model = MockServer::start(move |request| {
        let artwork = state
            .load::<generated::Artwork>(generated::FILE)
            .expect("artwork");
        if !matches!(artwork.get(&id), Some(None)) {
            return Reply::status(400);
        }
        if request.path == "/chat/completions" {
            return Reply::json(
                json!({"choices":[{"message":{"content":"A lighthouse in winter"}}]}),
            );
        }
        Reply::status(503)
    })
    .await;
    let mut ctx = context(
        &jellyfin,
        &dir,
        client(&jellyfin, &dir, Mode::Live).await,
        false,
    );
    ctx.trigger = crate::journal::Trigger::Scheduled;
    let cfg = Arc::get_mut(&mut ctx.config).expect("config");
    cfg.web.enabled = true;
    cfg.web.actions = true;
    cfg.posters.enabled = true;
    cfg.curator.enabled = true;
    cfg.curator.model = Some("text".into());
    cfg.curator.image_model = Some("poster".into());
    cfg.curator.base_url = Some(crate::config::BaseUrl::parse(model.url()).expect("url"));
    cfg.curator.max_requests = 1;
    let consent = generated::setting(cfg).expect("setting");
    ctx.state()
        .save(generated::OPT_IN, &consent)
        .expect("opt in");
    let item = ctx
        .jellyfin()
        .library_item(id)
        .await
        .expect("lookup")
        .expect("title");
    let title = Title::new(item, "skip");
    let mut art = generated::Artwork::default();
    assert!(
        !generate::create(&ctx, &title, &mut art)
            .await
            .expect("budget")
    );
    assert!(art.is_empty());
    assert!(model.requests().is_empty());
    Arc::get_mut(&mut ctx.config)
        .expect("config")
        .curator
        .max_requests = 2;
    let error = generate::create(&ctx, &title, &mut art)
        .await
        .expect_err("image failed");
    assert!(error.to_string().contains("503"), "{error}");
    let mut reloaded = ctx
        .state()
        .load::<generated::Artwork>(generated::FILE)
        .expect("reload");
    assert!(matches!(reloaded.get(&id), Some(None)));
    assert!(
        !generate::create(&ctx, &title, &mut reloaded)
            .await
            .expect("already attempted")
    );
    assert_eq!(model.requests().len(), 2);
}

#[tokio::test]
async fn a_separate_image_endpoint_gets_only_the_image_request_without_chat_credentials() {
    use super::{generate, generated, store::fnv};
    use crate::config::BaseUrl;
    use crate::secret::Secret;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let dir = TempDir::new();
    let jellyfin = MockServer::start(fake_jellyfin()).await;
    let chat = MockServer::start(|_| {
        Reply::json(json!({"choices":[{"message":{"content":"A lighthouse in winter"}}]}))
    })
    .await;
    let jpeg = crate::picture::Picture::blank(400, 600)
        .encode_jpeg(90)
        .expect("jpeg");
    let reply = json!({"data":[{"b64_json":STANDARD.encode(jpeg)}]});
    let image = MockServer::start(move |_| Reply::json(reply.clone())).await;
    let mut ctx = context(
        &jellyfin,
        &dir,
        client(&jellyfin, &dir, Mode::Live).await,
        false,
    );
    ctx.secrets = Arc::new(Secrets::new(None, Some(Secret::new("chat-key"))));
    let base = BaseUrl::parse(chat.url()).expect("url");
    let cfg = Arc::get_mut(&mut ctx.config).expect("config");
    cfg.web.enabled = true;
    cfg.web.actions = true;
    cfg.posters.enabled = true;
    cfg.curator.enabled = true;
    cfg.curator.model = Some("text".into());
    cfg.curator.image_model = Some("poster".into());
    cfg.curator.image_api = crate::curator::ImageApi::Openai;
    cfg.curator.base_url = Some(base.clone());
    cfg.curator.headers = crate::curator::Headers::try_from(std::collections::BTreeMap::from([(
        "x-session".to_owned(),
        "vetrina".to_owned(),
    )]))
    .expect("headers");
    let identity = serde_json::to_vec(&(base.as_str(), "text", "poster", "Openai")).expect("json");
    let shared = generated::setting(cfg).expect("setting");
    assert_eq!(shared, format!("{:016x}", fnv(&identity)));
    cfg.curator.image_base_url = Some(BaseUrl::parse(image.url()).expect("url"));
    let consent = generated::setting(cfg).expect("setting");
    assert_ne!(consent, shared);
    ctx.state()
        .save(generated::OPT_IN, &consent)
        .expect("opt in");
    let item = ctx
        .jellyfin()
        .library_item(ItemId::parse(MOVIE_A).expect("id"))
        .await
        .expect("lookup")
        .expect("title");
    let mut art = generated::Artwork::default();
    assert!(
        generate::create(&ctx, &Title::new(item, "skip"), &mut art)
            .await
            .expect("created")
    );
    let (chats, images) = (chat.requests(), image.requests());
    assert_eq!((chats.len(), images.len()), (1, 1));
    assert_eq!(chats[0].path, "/chat/completions");
    assert_eq!(chats[0].header("authorization"), Some("Bearer chat-key"));
    assert_eq!(chats[0].header("x-session"), Some("vetrina"));
    assert_eq!(images[0].path, "/images/generations");
    assert_eq!(images[0].header("authorization"), None);
    assert!(
        ctx.config()
            .curator
            .headers
            .map()
            .keys()
            .all(|name| images[0].header(name.as_str()).is_none())
    );
}

#[tokio::test]
async fn broken_generated_posters_fall_back_without_uploading_or_replacing_the_original() {
    use super::generated;
    for damaged in [false, true] {
        let dir = TempDir::new();
        let fallback = fake_jellyfin();
        let server = MockServer::start(move |request| {
            if request.path.ends_with("/RemoteImages") {
                return Reply::json(json!({"Images":[],"TotalRecordCount":0}));
            }
            fallback(request)
        })
        .await;
        let ctx = context(
            &server,
            &dir,
            client(&server, &dir, Mode::Live).await,
            false,
        );
        let id = ItemId::parse(MOVIE_A).expect("id");
        let store = Store::new(ctx.state(), true);
        let print = generated::Print {
            fingerprint: None,
            key: "0123456789abcdef".into(),
            model: "image".into(),
            width: 400,
            height: 600,
            created: Timestamp::UNIX_EPOCH,
        };
        if damaged {
            ctx.state()
                .save_bytes(&print.path(id), b"changed")
                .expect("damaged");
        }
        let art = generated::Artwork::from([(id, Some(print))]);
        ctx.state().save(generated::FILE, &art).expect("art");
        let report = rotate(&ctx).await.expect("only local");
        assert!(report.changes.is_empty());
        assert_eq!(report.errors.len(), 1);
        assert!(!store.rotation().expect("rotation").items.contains_key(&id));
        assert!(server.requests().iter().all(|r| r.method == "GET"));

        let rules = super::rules(&ctx.config().posters);
        let mut pools = store.pools().expect("pools");
        let mut pool = build(
            ["https://art.invalid/1", "https://art.invalid/2"]
                .into_iter()
                .map(|url| candidate(url, Some("en"), (900, 1350), (8.0, 5)))
                .collect(),
            rules,
        );
        pool.fetched = ctx.now().timestamp();
        let target = pool.posters[0].url.clone();
        let mut rotation = Rotation::default();
        rotation
            .items
            .insert(id, changed(&pool.posters[1].url, "tag"));
        store.save_rotation(&rotation).expect("last remote");
        pools.items.insert(id, pool);
        store.save_pools(&pools).expect("pools");
        store.save_original(id, &original()).expect("original");
        let report = rotate(&ctx).await.expect("fallback");
        assert_eq!(report.changes.len(), 1, "{report}");
        assert_eq!(report.changes[0].swap.as_ref().expect("swap").to, target);
        assert_eq!(report.errors.len(), 1);
        assert!(
            server
                .requests()
                .iter()
                .filter(|r| r.method == "POST")
                .all(|r| r.path.ends_with("/RemoteImages/Download"))
        );
        assert_eq!(
            store.load_original(id).expect("load").expect("saved").bytes,
            original().bytes
        );
    }
}

#[test]
fn a_chosen_next_poster_wins_and_makes_the_title_due() {
    let languages = ["en".to_owned()];
    let rules = Rules {
        languages: &languages,
        priority: &[],
        min_width: 600,
        size: 3,
        amp: false,
    };
    let pool = build(
        ["a", "b", "c"]
            .into_iter()
            .map(|url| candidate(url, Some("en"), (1000, 1500), (8.0, 10)))
            .collect(),
        rules,
    );
    let now = Timestamp::now();
    let entry = Entry {
        changed: Some(now - SignedDuration::from_hours(24)),
        tag: Some("t".into()),
        url: Some("a".into()),
        next: Some("c".into()),
        ..Entry::default()
    };
    assert_eq!(
        choose(&pool, Some(&entry), Some("t")).map(|poster| poster.url.as_str()),
        Some("c")
    );
    let titles = [title(1, Some("t"), false)];
    let mut rotation = Rotation::default();
    rotation.items.insert(titles[0].id, entry.clone());
    let calendar = Calendar {
        today: now.to_zoned_datetime(jiff::tz::TimeZone::UTC).date(),
        tz: jiff::tz::TimeZone::UTC,
    };
    assert_eq!(plan(&titles, &rotation, &calendar, 7).due, [0]);
    let mut entry = entry;
    entry.rotated(now, Some("t".into()), "c".into(), None);
    assert_eq!(entry.next, None);
    assert_eq!(entry.url.as_deref(), Some("c"));
}

#[tokio::test]
async fn added_job_builds_pools_only_for_titles_missing_from_the_cache() {
    let dir = TempDir::new();
    let fallback = fake_jellyfin();
    let server = MockServer::start(move |request| {
        if request.path.ends_with("/RemoteImages") {
            return Reply::json(json!({
                "Images": [{
                    "Url": "https://art.invalid/a.jpg", "ProviderName": "TheMovieDb",
                    "Width": 1000, "Height": 1500, "Language": "en"
                }],
                "TotalRecordCount": 1
            }));
        }
        fallback(request)
    })
    .await;
    let ctx = context(
        &server,
        &dir,
        client(&server, &dir, Mode::Live).await,
        false,
    );
    let store = Store::new(ctx.state(), true);
    let rules = super::rules(&ctx.config().posters);
    let mut pools = Pools {
        rules: rules.fingerprint(),
        items: std::collections::BTreeMap::new(),
    };
    for id in [MOVIE_A, MOVIE_C, SERIES_A] {
        pools
            .items
            .insert(ItemId::parse(id).expect("id"), Pool::unfetched());
    }
    store.save_pools(&pools).expect("seed pools");
    let report = added(&ctx).await.expect("added");
    assert_eq!(report.changes.len(), 1, "{report}");
    assert_eq!(report.changes[0].action, "pool");
    assert_eq!(
        report.changes[0].item,
        Some(ItemId::parse(MOVIE_B).unwrap())
    );
    let saved = store.pools().expect("pools");
    let pool = &saved.items[&ItemId::parse(MOVIE_B).unwrap()];
    assert_ne!(pool.fetched, Timestamp::UNIX_EPOCH);
    assert_eq!(pool.posters.len(), 1);
    let looked_up: Vec<String> = server
        .requests()
        .into_iter()
        .filter(|request| request.path.ends_with("/RemoteImages"))
        .map(|request| request.path)
        .collect();
    assert_eq!(looked_up, [format!("/Items/{MOVIE_B}/RemoteImages")]);
}

#[tokio::test]
async fn a_stale_pool_with_the_same_remote_images_only_gets_retimed() {
    let dir = TempDir::new();
    let fallback = fake_jellyfin();
    let server = MockServer::start(move |request| {
        if request.path.ends_with("/RemoteImages") {
            return Reply::json(json!({
                "Images": [{
                    "Url": "https://art.invalid/a.jpg", "ProviderName": "TheMovieDb",
                    "Width": 1000, "Height": 1500, "Language": "en"
                }],
                "TotalRecordCount": 1
            }));
        }
        fallback(request)
    })
    .await;
    let ctx = context(
        &server,
        &dir,
        client(&server, &dir, Mode::Live).await,
        false,
    );
    let id = ItemId::parse(MOVIE_A).expect("id");
    let store = Store::new(ctx.state(), true);
    let rules = super::rules(&ctx.config().posters);
    let remote = vec![candidate(
        "https://art.invalid/a.jpg",
        Some("en"),
        (1000, 1500),
        (8.0, 10),
    )];
    let mut pool = build(remote.clone(), rules);
    pool.source = Some(super::source_key(&remote));
    let old = ctx.now().timestamp() - SignedDuration::from_hours(24 * 40);
    pool.fetched = old;
    let mut copy = pool.posters[0].clone();
    copy.url = "https://art.invalid/old.jpg".into();
    pool.aside.push(super::pool::Aside {
        poster: copy,
        alike: pool.posters[0].url.clone(),
        distance: 0.5,
    });
    let pools = Pools {
        rules: rules.fingerprint(),
        items: std::collections::BTreeMap::from([(id, pool)]),
    };
    store.save_pools(&pools).expect("seed pools");
    let report = rotate(&ctx).await.expect("rotate");
    assert!(report.errors.is_empty(), "{report}");
    let saved = store.pools().expect("pools");
    let refreshed = &saved.items[&id];
    assert!(refreshed.fetched > old);
    assert_eq!(refreshed.aside.len(), 1);
    let requests = server.requests();
    assert!(requests.iter().all(|request| request.method == "GET"));
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path == format!("/Items/{MOVIE_A}/RemoteImages"))
            .count(),
        1
    );
}

#[tokio::test]
async fn rotation_uses_a_chosen_next_poster_and_clears_it() {
    let dir = TempDir::new();
    let server = MockServer::start(fake_jellyfin()).await;
    let ctx = context(
        &server,
        &dir,
        client(&server, &dir, Mode::Live).await,
        false,
    );
    let id = ItemId::parse(MOVIE_A).expect("id");
    let store = Store::new(ctx.state(), true);
    let rules = super::rules(&ctx.config().posters);
    let mut pool = build(
        ["https://art.invalid/a.jpg", "https://art.invalid/c.jpg"]
            .into_iter()
            .map(|url| candidate(url, Some("en"), (1000, 1500), (8.0, 10)))
            .collect(),
        rules,
    );
    pool.fetched = ctx.now().timestamp();
    let target = pool.posters[1].url.clone();
    let mut entry = changed(&pool.posters[0].url, "tag");
    entry.changed = Some(ctx.now().timestamp());
    entry.next = Some(target.clone());
    let mut rotation = Rotation::default();
    rotation.items.insert(id, entry);
    store.save_rotation(&rotation).expect("seed rotation");
    let pools = Pools {
        rules: rules.fingerprint(),
        items: std::collections::BTreeMap::from([(id, pool)]),
    };
    store.save_pools(&pools).expect("seed pools");
    store.save_original(id, &original()).expect("original");
    let report = rotate(&ctx).await.expect("rotate");
    assert_eq!(report.changes.len(), 1, "{report}");
    assert_eq!(report.changes[0].action, "rotate");
    assert_eq!(report.changes[0].swap.as_ref().expect("swap").to, target);
    let saved = store.rotation().expect("rotation");
    let entry = &saved.items[&id];
    assert_eq!(entry.url.as_deref(), Some(target.as_str()));
    assert_eq!(entry.next, None);
    let downloads: Vec<String> = server
        .requests()
        .into_iter()
        .filter(|request| request.method == "POST")
        .filter_map(|request| request.param("imageUrl"))
        .collect();
    assert_eq!(downloads, [target]);
}

#[test]
fn blacklisted_posters_are_removed_and_a_single_allowed_poster_is_left_alone() {
    let languages = ["en".to_owned()];
    let rules = Rules {
        languages: &languages,
        priority: &[],
        min_width: 600,
        size: 3,
        amp: false,
    };
    let pool = build(
        ["a", "b", "c"]
            .into_iter()
            .map(|url| candidate(url, Some("en"), (1000, 1500), (8.0, 10)))
            .collect(),
        rules,
    );
    let blocked = std::collections::BTreeSet::from(["b".to_owned()]);
    let allowed = pool.without_blocked(Some(&blocked));
    assert_eq!(allowed.posters.len(), 2);
    assert!(!allowed.held_by_blacklist());
    assert!(allowed.choose(None, None).is_some());

    let mut generated = build(
        vec![candidate("remote", Some("en"), (1000, 1500), (8.0, 10))],
        rules,
    );
    let mut local = generated.posters[0].clone();
    local.url = "vetrina:local".into();
    generated.posters.push(local);
    assert_eq!(
        generated.choose(None, None).map(|p| p.url.as_str()),
        Some("vetrina:local")
    );
    let blocked = std::collections::BTreeSet::from(["remote".to_owned()]);
    let only = generated.without_blocked(Some(&blocked));
    assert_eq!(only.posters.len(), 1);
    assert_eq!(only.posters[0].url, "vetrina:local");
    assert!(only.held_by_blacklist());
    assert!(only.choose(None, None).is_none());
}

#[tokio::test]
async fn rotation_leaves_a_title_alone_when_blacklisting_leaves_one_poster() {
    let dir = TempDir::new();
    let server = MockServer::start(fake_jellyfin()).await;
    let ctx = context(
        &server,
        &dir,
        client(&server, &dir, Mode::Live).await,
        false,
    );
    let id = ItemId::parse(MOVIE_A).expect("id");
    let store = Store::new(ctx.state(), true);
    let rules = super::rules(&ctx.config().posters);
    let mut pool = build(
        ["https://art.invalid/a.jpg", "https://art.invalid/b.jpg"]
            .into_iter()
            .map(|url| candidate(url, Some("en"), (1000, 1500), (8.0, 10)))
            .collect(),
        rules,
    );
    pool.fetched = ctx.now().timestamp();
    let blocked = pool.posters[1].url.clone();
    store
        .save_pools(&Pools {
            rules: rules.fingerprint(),
            items: std::collections::BTreeMap::from([(id, pool)]),
        })
        .expect("seed pools");
    ctx.state()
        .save(
            super::store::BLACKLIST_FILE,
            &super::store::Blacklist {
                items: std::collections::BTreeMap::from([(
                    id,
                    std::collections::BTreeSet::from([blocked]),
                )]),
            },
        )
        .expect("seed blacklist");
    let report = rotate(&ctx).await.expect("rotate");
    assert!(report.changes.is_empty(), "{report}");
    assert!(
        server
            .requests()
            .iter()
            .all(|request| request.method == "GET")
    );
}
