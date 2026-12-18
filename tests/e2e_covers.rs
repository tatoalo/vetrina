use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use vetrina::app::App;
use vetrina::config::{Config, HttpConfig};
use vetrina::http::Http;
use vetrina::jellyfin::Mode;
use vetrina::job::Cancel;
use vetrina::model::{CollectionId, ImageType, ItemKind};
use vetrina::picture::Picture;
use vetrina::report::Report;
use vetrina::secret::{Secret, Secrets};
use vetrina::state::StateStore;

macro_rules! check {
    ($condition:expr, $($message:tt)+) => {
        if !$condition {
            return Err(format!($($message)+));
        }
    };
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Proxy {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Proxy {
    async fn start(upstream: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let log = Arc::clone(&log);
                let upstream = upstream.clone();
                tokio::spawn(async move {
                    let _ = relay(client, &upstream, &log).await;
                });
            }
        });
        Self { url, seen }
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.seen.lock().expect("proxy log"))
    }
}

async fn relay(
    mut client: TcpStream,
    upstream: &str,
    log: &Mutex<Vec<String>>,
) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        let read = client.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(at) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n").filter(|line| !line.is_empty());
    let request = lines.next().unwrap_or_default().to_owned();
    let mut forwarded = format!("{request}\r\n");
    let mut length = 0;
    for line in lines {
        let name = line.split(':').next().unwrap_or_default().trim();
        if name.eq_ignore_ascii_case("content-length") {
            length = line[name.len() + 1..].trim().parse().unwrap_or(0);
        }
        if !name.eq_ignore_ascii_case("connection") && !name.eq_ignore_ascii_case("host") {
            forwarded.push_str(line);
            forwarded.push_str("\r\n");
        }
    }
    forwarded.push_str(&format!("host: {upstream}\r\nconnection: close\r\n\r\n"));
    while buffer.len() < head_end + length {
        let read = client.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    log.lock().expect("proxy log").push(request);
    let mut server = TcpStream::connect(upstream).await?;
    server.write_all(forwarded.as_bytes()).await?;
    server.write_all(&buffer[head_end..]).await?;
    tokio::io::copy(&mut server, &mut client).await?;
    client.shutdown().await
}

struct Raw {
    http: Http,
    url: String,
    auth: String,
}

impl Raw {
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<bytes::Bytes, String> {
        let fetched = self
            .http
            .fetch(request.header("Authorization", &self.auth))
            .await
            .map_err(|error| error.to_string())?;
        if fetched.status.is_success() {
            Ok(fetched.body)
        } else {
            Err(format!("HTTP {}", fetched.status))
        }
    }

    async fn get(&self, path: &str) -> Result<bytes::Bytes, String> {
        self.send(self.http.client().get(format!("{}{path}", self.url)))
            .await
    }

    async fn json(&self, path: &str) -> Result<Value, String> {
        serde_json::from_slice(&self.get(path).await?).map_err(|error| error.to_string())
    }

    async fn user(&self) -> Result<String, String> {
        let users = self.json("/Users").await?;
        users
            .as_array()
            .into_iter()
            .flatten()
            .find(|user| user["Policy"]["IsAdministrator"] == true)
            .and_then(|user| user["Id"].as_str())
            .map(str::to_owned)
            .ok_or_else(|| "no administrator".to_owned())
    }

    async fn record(&self, id: CollectionId) -> Result<Value, String> {
        let user = self.user().await?;
        self.json(&format!("/Users/{user}/Items/{id}")).await
    }

    async fn save(&self, id: CollectionId, record: &Value) -> Result<(), String> {
        let request = self
            .http
            .client()
            .post(format!("{}/Items/{id}", self.url))
            .json(record);
        self.send(request).await.map(drop)
    }

    async fn upload(&self, id: CollectionId, kind: ImageType, jpeg: &[u8]) -> Result<(), String> {
        let request = self
            .http
            .client()
            .post(format!("{}/Items/{id}/Images/{kind}", self.url))
            .header("Content-Type", "image/jpeg")
            .body(base64(jpeg));
        self.send(request).await.map(drop)
    }

    async fn find(&self, name: &str) -> Result<Option<CollectionId>, String> {
        let listed = self
            .json("/Items?recursive=true&includeItemTypes=BoxSet")
            .await?;
        Ok(listed["Items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| item["Name"] == name)
            .and_then(|item| item["Id"].as_str())
            .and_then(|id| id.parse().ok())
            .map(CollectionId::new))
    }

    async fn locked_titles(&self) -> Result<Vec<String>, String> {
        let listed = self
            .json("/Items?recursive=true&includeItemTypes=Movie,Series&isLocked=true&collapseBoxSetItems=false")
            .await?;
        Ok(listed["Items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["Name"].as_str().map(str::to_owned))
            .collect())
    }

    async fn cover(&self, id: CollectionId) -> Result<(Vec<u8>, Picture), String> {
        let jpeg = self
            .get(&format!("/Items/{id}/Images/Primary?format=Jpg"))
            .await?
            .to_vec();
        let picture = Picture::decode_jpeg(&jpeg).map_err(|error| error.to_string())?;
        Ok((jpeg, picture))
    }
}

fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let triple = chunk.iter().enumerate().fold(0u32, |acc, (at, byte)| {
            acc | u32::from(*byte) << (16 - 8 * at)
        });
        for at in 0..4 {
            if at <= chunk.len() {
                output.push(char::from(
                    ALPHABET[(triple >> (18 - 6 * at) & 63) as usize],
                ));
            } else {
                output.push('=');
            }
        }
    }
    output
}

fn solid(rgb: [u8; 3]) -> Vec<u8> {
    Picture::from_rgb(400, 600, rgb.repeat(400 * 600))
        .expect("picture")
        .encode_jpeg(90)
        .expect("jpeg")
}

fn actions(report: &Report) -> Vec<&'static str> {
    report.changes.iter().map(|change| change.action).collect()
}

struct Env {
    raw: Raw,
    proxy: Proxy,
    api_key: Secret,
    dir: PathBuf,
    name: String,
    shots: Option<PathBuf>,
    created: Mutex<Option<CollectionId>>,
}

impl Env {
    fn config(&self, open: bool, titles: &[String]) -> Config {
        let window = if open {
            "window = \"01-01..12-31\"\n"
        } else {
            ""
        };
        let text = format!(
            "timezone = \"Europe/Rome\"\nstate_dir = {:?}\n[jellyfin]\nurl = {:?}\nlibraries = [\"Movies\", \"Shows\"]\n[seasons]\nenabled = true\n[[seasons.season]]\nkey = \"e2e\"\nname = {:?}\n{window}include = {titles:?}\n",
            self.dir.display().to_string(),
            self.proxy.url,
            self.name,
        );
        Config::from_toml(&text, Path::new("e2e-covers.toml")).expect("config")
    }

    async fn run(&self, config: &Config, job: &str, dry_run: bool) -> Report {
        let app = App::new(config.clone(), self.api_key.clone(), Secrets::default()).expect("app");
        let job = app.job(job).expect("job");
        app.execute(job, dry_run, &Cancel::default()).await
    }

    fn shot(&self, n: usize, jpeg: &[u8]) {
        if let Some(dir) = &self.shots {
            std::fs::create_dir_all(dir).expect("shots dir");
            std::fs::write(dir.join(format!("e2e-cover-{n}.jpg")), jpeg).expect("shot");
        }
    }

    async fn titles(&self) -> Result<Vec<String>, String> {
        let config = self.config(true, &[]);
        let app = App::new(config, self.api_key.clone(), Secrets::default()).expect("app");
        let client = app.connect(Mode::DryRun).await.map_err(|e| e.to_string())?;
        let mut scan = client.scan(&[ItemKind::Movie, ItemKind::Series]);
        let mut titles = Vec::new();
        while let Some(item) = scan.next().await.map_err(|e| e.to_string())? {
            if item.image_tag(ImageType::Primary).is_some() && titles.len() < 6 {
                titles.push(match item.year {
                    Some(year) => format!("{} ({year})", item.name),
                    None => item.name.clone(),
                });
            }
        }
        self.proxy.take();
        Ok(titles)
    }
}

async fn steps(env: &Env) -> Result<(), String> {
    check!(
        env.raw.find(&env.name).await?.is_none(),
        "a collection named {:?} already exists on the test server",
        env.name
    );
    let locked = env.raw.locked_titles().await?;
    check!(
        locked.is_empty(),
        "unlock these titles on the test server first: {locked:?}"
    );
    let titles = env.titles().await?;
    check!(
        titles.len() >= 5,
        "the test server has too few posters: {titles:?}"
    );
    let open = env.config(true, &titles);
    let text = format!(
        "{} picks from your library, on from 1 January to 31 December.",
        env.name
    );

    let dry = env.run(&open, "seasons", true).await;
    check!(dry.is_ok() && actions(&dry) == ["create"], "dry run: {dry}");
    check!(
        env.raw.find(&env.name).await?.is_none(),
        "the dry run created the collection"
    );

    env.proxy.take();
    let live = env.run(&open, "seasons", false).await;
    check!(
        live.is_ok() && actions(&live) == ["create", "describe", "cover"],
        "live run: {live}"
    );
    let created = env.proxy.take();
    check!(
        created
            .iter()
            .any(|line| line.starts_with("POST /Collections?") && line.contains("isLocked=true")),
        "the collection was not created locked: {created:?}"
    );
    let id = env.raw.find(&env.name).await?.ok_or("no collection")?;
    *env.created.lock().expect("created") = Some(id);
    tokio::time::sleep(Duration::from_secs(8)).await;
    let record = env.raw.record(id).await?;
    let state = StateStore::open(&env.dir).map_err(|e| e.to_string())?;
    let covers: Value = state
        .load("covers/collections.json")
        .map_err(|e| e.to_string())?;
    let recorded = &covers[id.to_string()];
    check!(record["LockData"] == true, "not locked: {record}");
    let locked = env.raw.locked_titles().await?;
    check!(
        locked.is_empty(),
        "creating the collection locked these titles: {locked:?}"
    );
    check!(
        record["ProviderIds"]
            .as_object()
            .is_none_or(|ids| ids.is_empty()),
        "the creation refresh matched it: {}",
        record["ProviderIds"]
    );
    check!(
        record["Overview"] == text.as_str(),
        "overview {}",
        record["Overview"]
    );
    check!(
        record["ImageTags"]["Primary"] == recorded["cover"]["tag"]
            && recorded["overview"] == text.as_str(),
        "the face did not survive the creation refresh: {record} vs {recorded}"
    );
    let (jpeg, cover) = env.raw.cover(id).await?;
    check!(
        (cover.width(), cover.height()) == (1000, 1500),
        "the cover is {}x{}",
        cover.width(),
        cover.height()
    );
    env.shot(1, &jpeg);

    let quiet = env.run(&open, "covers", false).await;
    let fetched = env.proxy.take();
    check!(
        quiet.is_ok() && quiet.changes.is_empty() && quiet.skipped == 0,
        "unchanged run: {quiet}"
    );
    check!(
        !fetched.iter().any(|line| line.contains("/Images")),
        "an unchanged run touched pictures: {fetched:?}"
    );

    let foreign = solid([180, 20, 20]);
    let mut matched = env.raw.record(id).await?;
    matched["ProviderIds"] = json!({ "Tmdb": "1192248" });
    matched["Overview"] =
        json!("Collection of Christmas movies featuring characters Kim and Theo.");
    matched["LockData"] = json!(false);
    env.raw.save(id, &matched).await?;
    env.raw.upload(id, ImageType::Primary, &foreign).await?;
    env.raw.upload(id, ImageType::Thumb, &foreign).await?;
    let healed = env.run(&open, "covers", false).await;
    let record = env.raw.record(id).await?;
    let locked = env.raw.locked_titles().await?;
    check!(
        record["LockData"] == false && locked.is_empty(),
        "the healing run changed locks: collection {}, titles {locked:?}",
        record["LockData"]
    );
    check!(
        healed.is_ok() && actions(&healed) == ["unmatch", "describe", "clear", "cover"],
        "healing run: {healed}"
    );
    check!(
        record["ProviderIds"]
            .as_object()
            .is_none_or(|ids| ids.is_empty())
            && record["Overview"] == text.as_str()
            && record["ImageTags"].get("Thumb").is_none(),
        "not healed: {record}"
    );
    let (jpeg, cover) = env.raw.cover(id).await?;
    check!(
        jpeg != foreign && cover.width() == 1000,
        "the false match's cover stayed"
    );
    env.shot(2, &jpeg);

    let mut edited = env.raw.record(id).await?;
    edited["Overview"] = json!("Picked by hand.");
    env.raw.save(id, &edited).await?;
    env.raw
        .upload(id, ImageType::Primary, &solid([20, 20, 180]))
        .await?;
    let hand = env.raw.record(id).await?["ImageTags"]["Primary"].clone();
    for round in 1..=2 {
        let kept = env.run(&open, "covers", false).await;
        check!(
            kept.is_ok() && kept.changes.is_empty() && kept.skipped == 1,
            "round {round} with a cover set by hand: {kept}"
        );
    }
    let record = env.raw.record(id).await?;
    check!(
        record["ImageTags"]["Primary"] == hand && record["Overview"] == "Picked by hand.",
        "a hand-made face was changed: {record}"
    );

    let closed = env.config(false, &titles);
    let deleted = env.run(&closed, "seasons", false).await;
    check!(
        deleted.is_ok() && actions(&deleted) == ["delete"],
        "closing run: {deleted}"
    );
    let pruned = env.run(&closed, "covers", false).await;
    check!(
        pruned.is_ok() && pruned.changes.is_empty(),
        "run after the delete: {pruned}"
    );
    let covers: Value = state
        .load("covers/collections.json")
        .map_err(|e| e.to_string())?;
    check!(
        covers.get(id.to_string()).is_none(),
        "the deleted collection is still in the covers state: {covers}"
    );
    let locked = env.raw.locked_titles().await?;
    check!(locked.is_empty(), "titles left locked: {locked:?}");
    Ok(())
}

#[tokio::test]
async fn collections_get_a_face_that_lasts() {
    let (Ok(url), Ok(api_key)) = (
        std::env::var("VETRINA_E2E_JELLYFIN_URL"),
        std::env::var("VETRINA_E2E_JELLYFIN_API_KEY"),
    ) else {
        eprintln!("VETRINA_E2E_JELLYFIN_URL is not set; skipping");
        return;
    };
    let address = reqwest::Url::parse(&url).expect("url");
    let upstream = format!(
        "{}:{}",
        address.host_str().expect("host"),
        address.port_or_known_default().expect("port")
    );
    let dir =
        Scratch(std::env::temp_dir().join(format!("vetrina-e2e-covers-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).expect("scratch dir");
    let env = Env {
        raw: Raw {
            http: Http::new(&HttpConfig::default()).expect("http"),
            url: url.trim_end_matches('/').to_owned(),
            auth: format!("MediaBrowser Token=\"{api_key}\""),
        },
        proxy: Proxy::start(upstream).await,
        api_key: Secret::new(api_key),
        dir: dir.0.clone(),
        name: std::env::var("VETRINA_E2E_COVERS_NAME").unwrap_or_else(|_| "Christmas".into()),
        shots: std::env::var_os("VETRINA_E2E_COVERS_SHOTS").map(PathBuf::from),
        created: Mutex::new(None),
    };

    let outcome = steps(&env).await;

    let created = *env.created.lock().expect("created");
    if let Some(id) = created
        && env.raw.find(&env.name).await == Ok(Some(id))
    {
        let request = env
            .raw
            .http
            .client()
            .delete(format!("{}/Items/{id}", env.raw.url));
        let _ = env.raw.send(request).await;
    }
    outcome.expect("collection face");
}
