use std::collections::HashSet;
use std::path::Path;

use serde_json::json;

use super::classify;
use super::llm::extract_json;
use super::shelves::{self, Proposal, Rules};
use crate::config::Config;
use crate::model::SeasonKey;

fn key(text: &str) -> SeasonKey {
    SeasonKey::parse(text).expect("season key")
}

#[test]
fn extracts_json_from_chatty_answers() {
    let fenced =
        "Sure! Here you go:\n```json\n{\"titles\": [{\"index\": 1}]}\n```\nEnjoy {the} list.";
    assert_eq!(
        extract_json(fenced),
        Some(json!({ "titles": [{ "index": 1 }] }))
    );
    let thinking = "<think>maybe {\"titles\": []} works?</think>\n{\"shelves\": []}";
    assert_eq!(extract_json(thinking), Some(json!({ "shelves": [] })));
    assert_eq!(extract_json("no json at all"), None);
}

#[test]
fn classify_answers_cannot_reach_unlisted_titles() {
    let keys = [key("christmas"), key("halloween")];
    let answer = json!({ "titles": [
        { "index": 1, "seasons": [
            { "key": "christmas", "confidence": 0.9 },
            { "key": "easter", "confidence": 1.0 },
            { "key": "halloween", "confidence": 1.5 },
        ] },
        { "index": 0, "seasons": [{ "key": "christmas", "confidence": 1.0 }] },
        { "index": 4, "seasons": [{ "key": "christmas", "confidence": 1.0 }] },
        { "index": 999, "seasons": [{ "key": "christmas", "confidence": 1.0 }] },
        { "index": 1, "seasons": [{ "key": "halloween", "confidence": 1.0 }] },
        { "index": 2, "christmas": 1.0 },
        { "index": "3", "seasons": [{ "key": "Halloween", "confidence": "0.4" }] },
    ] });
    let read = classify::read_answer(&answer, 3, &keys).expect("usable answer");
    let titles: Vec<(usize, Vec<(String, f32)>)> = read
        .titles
        .iter()
        .map(|(at, seasons)| {
            (
                *at,
                seasons
                    .iter()
                    .map(|(key, confidence)| (key.to_string(), *confidence))
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        titles,
        [
            (0, vec![("christmas".to_owned(), 0.9)]),
            (2, vec![("halloween".to_owned(), 0.4)]),
        ]
    );
    assert_eq!(read.dropped, 7);

    let shifted = json!({ "titles": [{ "index": 7, "seasons": [] }] });
    assert!(classify::read_answer(&shifted, 3, &keys).is_err());
    assert!(classify::read_answer(&json!({ "answer": [] }), 3, &keys).is_err());
}

#[test]
fn shelf_answers_keep_only_valid_shelves() {
    let avoid: HashSet<String> = ["snow days".to_owned(), "christmas".to_owned()].into();
    let taken: HashSet<String> = ["weekly their list".to_owned()].into();
    let rules = Rules {
        count: 2,
        min: 3,
        max: 4,
        prefix: "Weekly: ",
        avoid: &avoid,
        taken: &taken,
    };
    let answer = json!({ "shelves": [
        { "name": "Snow Days", "titles": [1, 2, 3] },
        { "name": "Their: List", "titles": [1, 2, 3] },
        { "name": "Too Small", "titles": [1, 1, 2, 0, 99] },
        { "name": "  \"Night / Owls?\" ", "blurb": " \"Films for\n  the small hours.\" ", "titles": [5, 5, 4, 3, 2, 1, 6] },
        { "name": "night owls", "titles": [1, 2, 3] },
        { "name": "", "titles": [1, 2, 3] },
        { "name": "Second", "titles": [1, 2, 3] },
        { "name": "Third", "titles": [1, 2, 3] },
    ] });
    let shelves = shelves::read_answer(&answer, 5, &rules).expect("usable answer");
    assert_eq!(
        shelves,
        [
            Proposal {
                name: "Night Owls".into(),
                blurb: Some("Films for the small hours.".into()),
                titles: vec![4, 3, 2, 1],
            },
            Proposal {
                name: "Second".into(),
                blurb: None,
                titles: vec![0, 1, 2],
            },
        ]
    );
    let none = json!({ "shelves": [{ "name": "Tiny", "titles": [1, 2] }] });
    let problem = shelves::read_answer(&none, 5, &rules).expect_err("no usable shelf");
    assert!(problem.contains("at least 3"), "{problem}");

    assert_eq!(shelves::retire_count(4, 1, 4), 1);
    assert_eq!(shelves::retire_count(4, 4, 4), 4);
    assert_eq!(shelves::retire_count(2, 4, 4), 2);
    assert_eq!(shelves::retire_count(4, 1, 2), 3);
    assert_eq!(shelves::retire_count(0, 3, 4), 0);
}

#[test]
fn config_errors_name_the_key() {
    let toml = "[jellyfin]\nurl = \"http://jellyfin:8096\"\nlibraries = [\"Movies\"]\n\n[curator]\nshelf_min_titles = 8\nshelf_max_titles = 5\n";
    let error = Config::from_toml(toml, Path::new("vetrina.toml"))
        .expect_err("invalid curator config")
        .to_string();
    assert!(error.contains("curator.shelf_max_titles"), "{error}");
    let toml = "[jellyfin]\nurl = \"http://jellyfin:8096\"\nlibraries = [\"Movies\"]\n\n[curator.headers]\nAuthorization = \"Bearer x\"\n";
    let error = Config::from_toml(toml, Path::new("vetrina.toml"))
        .expect_err("reserved header")
        .to_string();
    assert!(error.contains("curator.headers.Authorization"), "{error}");
    let toml = "[jellyfin]\nurl = \"http://jellyfin:8096\"\nlibraries = [\"Movies\"]\n\n[curator.headers]\nTransfer-Encoding = \"gzip\"\n";
    let error = Config::from_toml(toml, Path::new("vetrina.toml"))
        .expect_err("transport header")
        .to_string();
    assert!(
        error.contains("curator.headers.Transfer-Encoding"),
        "{error}"
    );
}
