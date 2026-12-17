use std::path::{Path, PathBuf};

use vetrina::app::App;
use vetrina::config::Config;
use vetrina::jellyfin::{Client, Image, Mode};
use vetrina::job::{Cancel, Job};
use vetrina::model::{ImageType, ItemId};
use vetrina::report::Report;
use vetrina::secret::{Secret, Secrets};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("vetrina-e2e-posters-{}", std::process::id()));
        std::fs::create_dir_all(&path).expect("scratch dir");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn changed(report: &Report, action: &str) -> Vec<ItemId> {
    report
        .changes
        .iter()
        .filter(|change| change.action == action)
        .filter_map(|change| change.item)
        .collect()
}

async fn run(app: &App, job: &Job, dry_run: bool) -> Report {
    app.execute(job, dry_run, &Cancel::default()).await
}

#[tokio::test]
async fn rotation_keeps_the_original_and_restore_puts_it_back() {
    let (Ok(url), Ok(api_key)) = (
        std::env::var("VETRINA_E2E_JELLYFIN_URL"),
        std::env::var("VETRINA_E2E_JELLYFIN_API_KEY"),
    ) else {
        eprintln!("VETRINA_E2E_JELLYFIN_URL is not set; skipping");
        return;
    };
    let libraries =
        std::env::var("VETRINA_E2E_LIBRARIES").unwrap_or_else(|_| "Movies,Shows".into());
    let libraries: Vec<&str> = libraries.split(',').map(str::trim).collect();
    let scratch = Scratch::new();
    let toml = format!(
        "state_dir = {:?}\n[jellyfin]\nurl = {url:?}\nlibraries = {libraries:?}\n[posters]\nmax_per_run = 1\n",
        scratch.0
    );
    let config = Config::from_toml(&toml, Path::new("e2e_posters.toml")).expect("config");
    let app = App::new(config, Secret::new(api_key), Secrets::default()).expect("app");
    let rotate = app.job("posters").expect("posters job");
    let restore = app.job("posters.restore").expect("restore job");
    let client = app.connect(Mode::DryRun).await.expect("connect");

    let planned = run(&app, rotate, true).await;
    assert!(planned.is_ok(), "{planned}");
    let [id] = changed(&planned, "rotate")[..] else {
        panic!("the dry run should rotate exactly one poster: {planned}");
    };
    assert!(!scratch.0.join("posters").exists(), "a dry run wrote state");
    let before = poster(&client, id).await;

    let outcome = exercise(&app, rotate, &client, &scratch, id, &before).await;
    let restored = run(&app, restore, false).await;
    let after = poster(&client, id).await;
    outcome.expect("rotation");
    assert!(restored.is_ok(), "{restored}");
    assert_eq!(changed(&restored, "restore"), [id]);
    assert!(
        after.bytes == before.bytes,
        "the original poster was not restored"
    );
    assert!(!scratch.0.join(format!("posters/originals/{id}")).exists());
}

async fn exercise(
    app: &App,
    rotate: &Job,
    client: &Client,
    scratch: &Scratch,
    id: ItemId,
    before: &Image,
) -> Result<(), String> {
    let first = run(app, rotate, false).await;
    if !first.is_ok() || changed(&first, "rotate") != [id] {
        return Err(format!("the live run did not rotate {id}: {first}"));
    }
    let saved = std::fs::read(scratch.0.join(format!("posters/originals/{id}")))
        .map_err(|error| format!("no saved original: {error}"))?;
    let header = format!("{}\n", before.content_type);
    if !saved.starts_with(header.as_bytes()) || saved[header.len()..] != before.bytes[..] {
        return Err("the saved original differs from the poster before the change".into());
    }
    if fetch(client, id).await?.bytes == before.bytes {
        return Err("the poster did not change".into());
    }
    let again = run(app, rotate, true).await;
    if !again.is_ok() || again.changes.iter().any(|change| change.item == Some(id)) {
        return Err(format!("the cooldown did not hold for {id}: {again}"));
    }
    Ok(())
}

async fn fetch(client: &Client, id: ItemId) -> Result<Image, String> {
    client
        .image(id, ImageType::Primary)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("{id} has no poster"))
}

async fn poster(client: &Client, id: ItemId) -> Image {
    fetch(client, id).await.expect("poster")
}
