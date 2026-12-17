use bytes::Bytes;

use super::{Error, Image, Mode, Refusal};
use crate::model::{CollectionId, ImageType, ItemId, ItemKind};
use crate::testkit::{
    MOVIE_A, MOVIE_B, MockServer, NEW_BOXSET, SERIES_A, TempDir, USER_BOXSET, VIDEO, YOUTUBE,
    client, fake_jellyfin,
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
    let server = MockServer::start(fake_jellyfin()).await;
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
    jellyfin.delete_collection(created).await.expect("delete");
    assert_eq!(
        mutating(&server),
        [
            "POST /Collections".to_owned(),
            format!("DELETE /Items/{NEW_BOXSET}")
        ]
    );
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
