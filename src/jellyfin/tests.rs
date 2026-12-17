use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;

use super::{Error, Image, Mode, Refusal};
use crate::model::{CollectionId, ImageType, ItemId, ItemKind};
use crate::testkit::{
    MOVIE_A, MOVIE_B, MockServer, NEW_BOXSET, Reply, SERIES_A, TempDir, USER_BOXSET, VIDEO,
    YOUTUBE, client, fake_jellyfin,
};

fn id(text: &str) -> ItemId {
    ItemId::parse(text).expect("valid id")
}

fn mutating(server: &MockServer) -> Vec<String> {
    server
        .requests()
        .into_iter()
        .filter(|request| request.method != "GET")
        .map(|request| format!("{} {}", request.method, request.path))
        .collect()
}

#[tokio::test]
async fn delete_collection_refuses_anything_but_an_owned_boxset() {
    let lingering = Arc::new(AtomicBool::new(true));
    let fake = fake_jellyfin();
    let server = MockServer::start({
        let lingering = Arc::clone(&lingering);
        move |request| {
            if request.path == "/Environment/DirectoryContents" && lingering.load(Ordering::SeqCst)
            {
                return Reply::json(serde_json::json!([
                    { "Name": "Ours [boxset]", "Path": "/config/data/collections/Ours [boxset]", "Type": "Directory" }
                ]));
            }
            fake(request)
        }
    })
    .await;
    let state = TempDir::new();
    let jellyfin = client(&server, &state, Mode::Live).await;

    let movie = jellyfin
        .delete_collection(CollectionId::new(id(MOVIE_A)))
        .await;
    assert!(matches!(
        movie,
        Err(Error::Refused(Refusal::NotACollection {
            kind: ItemKind::Movie,
            ..
        }))
    ));

    let unowned = jellyfin
        .delete_collection(CollectionId::new(id(USER_BOXSET)))
        .await;
    assert!(matches!(
        unowned,
        Err(Error::Refused(Refusal::NotOwned { .. }))
    ));
    assert!(mutating(&server).is_empty());

    let created = jellyfin
        .create_collection("Ours", &[id(MOVIE_A)])
        .await
        .expect("create");
    assert_eq!(created, CollectionId::new(id(NEW_BOXSET)));
    for _ in 0..2 {
        assert!(matches!(
            jellyfin.delete_collection(created).await,
            Err(Error::Lingering { .. })
        ));
    }
    lingering.store(false, Ordering::SeqCst);
    jellyfin.delete_collection(created).await.expect("delete");
    assert_eq!(
        mutating(&server),
        [
            "POST /Collections".to_owned(),
            format!("DELETE /Items/{NEW_BOXSET}"),
        ]
    );
}

#[tokio::test]
async fn an_interrupted_create_is_owned_by_its_module_on_the_next_use() {
    let fail = Arc::new(AtomicBool::new(true));
    let fake = fake_jellyfin();
    let server = MockServer::start({
        let fail = Arc::clone(&fail);
        move |request| {
            let lookup =
                request.method == "GET" && request.param("ids").as_deref() == Some(NEW_BOXSET);
            if lookup && fail.swap(false, Ordering::SeqCst) {
                return Reply::status(500);
            }
            fake(request)
        }
    })
    .await;
    let state = TempDir::new();
    let first = client(&server, &state, Mode::Live).await.scoped("seasons");
    let failed = first.create_collection("Ours", &[id(MOVIE_A)]).await;
    assert!(matches!(failed, Err(Error::Status { .. })), "{failed:?}");

    let ours = CollectionId::new(id(NEW_BOXSET));
    let admin = client(&server, &state, Mode::Live).await;
    let seasons = admin.scoped("seasons");
    let curator = admin.scoped("curator");
    assert!(seasons.owns(ours).await.expect("owns"));
    assert!(admin.owns(ours).await.expect("owns"));
    assert!(!curator.owns(ours).await.expect("owns"));
    assert!(
        !seasons
            .owns(CollectionId::new(id(USER_BOXSET)))
            .await
            .expect("owns")
    );
    let listed = curator.collections().await.expect("collections");
    assert!(listed.iter().all(|collection| !collection.owned));
    assert!(matches!(
        curator.delete_collection(ours).await,
        Err(Error::Refused(Refusal::NotOwned { .. }))
    ));
    assert!(matches!(
        curator.create_collection("ours", &[id(MOVIE_B)]).await,
        Err(Error::Refused(Refusal::NameTaken { .. }))
    ));
    seasons.delete_collection(ours).await.expect("delete");
}

#[tokio::test]
async fn an_interrupted_create_claims_only_what_it_could_have_made() {
    const THEIRS: &str = "40000000000000000000000000000009";
    for (status, name, member, later, claimed) in [
        (500, "Christmas Movies", MOVIE_A, 0, true),
        (500, "christmas movies", MOVIE_A, 0, false),
        (500, "Christmas  Movies", MOVIE_A, 0, false),
        (500, "Christmas Movies", MOVIE_B, 0, false),
        (500, "Christmas Movies", MOVIE_A, 90, false),
        (400, "Christmas Movies", MOVIE_A, 0, false),
    ] {
        let made = Arc::new(AtomicBool::new(false));
        let fake = fake_jellyfin();
        let server = MockServer::start({
            let made = Arc::clone(&made);
            let theirs = serde_json::json!({
                "Id": THEIRS,
                "Name": name,
                "Type": "BoxSet",
                "Path": format!("/config/data/collections/{name} [boxset]"),
                "DateCreated": (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(later)).to_string(),
            });
            move |request| {
                if request.method == "POST" && request.path == "/Collections" {
                    return Reply::status(status);
                }
                let listing = request.param("includeItemTypes").as_deref() == Some("BoxSet")
                    || request.param("ids").as_deref() == Some(THEIRS);
                if made.load(Ordering::SeqCst) && listing {
                    return Reply::json(
                        serde_json::json!({ "Items": [theirs], "TotalRecordCount": 1 }),
                    );
                }
                if request.param("parentId").as_deref() == Some(THEIRS) {
                    return Reply::json(serde_json::json!({
                        "Items": [{ "Id": member, "Name": "Member", "Type": "Movie" }],
                        "TotalRecordCount": 1,
                    }));
                }
                fake(request)
            }
        })
        .await;
        let state = TempDir::new();
        let seasons = client(&server, &state, Mode::Live).await.scoped("seasons");
        let failed = seasons
            .create_collection("Christmas Movies", &[id(MOVIE_A)])
            .await;
        assert!(matches!(failed, Err(Error::Status { .. })), "{failed:?}");

        made.store(true, Ordering::SeqCst);
        let seasons = client(&server, &state, Mode::Live).await.scoped("seasons");
        let listed = seasons.collections().await.expect("collections");
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0].owned, claimed,
            "{status} {name:?} {member} +{later}s"
        );
        if !claimed {
            assert!(matches!(
                seasons
                    .delete_collection(CollectionId::new(id(THEIRS)))
                    .await,
                Err(Error::Refused(Refusal::NotOwned { .. }))
            ));
        }
    }
}

#[tokio::test]
async fn dry_run_sends_no_mutating_request() {
    let server = MockServer::start(fake_jellyfin()).await;
    let state = TempDir::new();
    let jellyfin = client(&server, &state, Mode::DryRun).await;

    let created = jellyfin
        .create_collection("Dry", &[id(MOVIE_A), id(SERIES_A)])
        .await
        .expect("create");
    assert!(created.is_placeholder());
    jellyfin
        .add_to_collection(created, &[id(MOVIE_B)])
        .await
        .expect("add");
    jellyfin
        .remove_from_collection(created, &[id(MOVIE_A)])
        .await
        .expect("remove");
    jellyfin.delete_collection(created).await.expect("delete");
    jellyfin
        .download_remote_image(id(MOVIE_A), ImageType::Primary, "https://example.org/p.jpg")
        .await
        .expect("download");
    let image = Image {
        content_type: "image/jpeg".into(),
        bytes: Bytes::from_static(b"jpeg"),
    };
    jellyfin
        .upload_image(id(MOVIE_B), ImageType::Primary, &image)
        .await
        .expect("upload");

    let outside = jellyfin
        .upload_image(id(VIDEO), ImageType::Primary, &image)
        .await;
    assert!(matches!(
        outside,
        Err(Error::Refused(Refusal::OutOfScope { .. }))
    ));
    assert_eq!(mutating(&server), Vec::<String>::new());
}

#[tokio::test]
async fn scan_never_leaves_the_allow_list() {
    let server = MockServer::start(fake_jellyfin()).await;
    let state = TempDir::new();
    let jellyfin = client(&server, &state, Mode::Live).await;

    let mut scan = jellyfin.scan(&[ItemKind::Movie, ItemKind::Series]);
    let mut seen = Vec::new();
    while let Some(item) = scan.next().await.expect("scan") {
        seen.push((item.name, item.library.to_string()));
    }
    assert_eq!(
        seen,
        [
            ("Alpha".to_owned(), "Movies".to_owned()),
            ("Bravo".to_owned(), "Movies".to_owned()),
            ("Charlie".to_owned(), "Movies".to_owned()),
            ("Delta".to_owned(), "Shows".to_owned()),
        ]
    );
    assert!(
        server
            .requests()
            .iter()
            .all(|request| request.param("parentId").as_deref() != Some(YOUTUBE))
    );

    let movies = jellyfin.library("Movies").expect("movies");
    assert_eq!(
        jellyfin
            .count(movies, &[ItemKind::Movie])
            .await
            .expect("count"),
        3
    );
    let named = jellyfin
        .scan(&[ItemKind::Movie])
        .library("YouTube")
        .next()
        .await;
    assert!(matches!(named, Err(Error::UnknownLibrary(_))));
    assert!(
        jellyfin
            .library_item(id(VIDEO))
            .await
            .expect("lookup")
            .is_none()
    );
}
