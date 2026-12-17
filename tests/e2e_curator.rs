use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use vetrina::app::App;
use vetrina::config::Config;
use vetrina::jellyfin::{Client, Collection, Mode};
use vetrina::job::Cancel;
use vetrina::model::{CollectionId, ItemId, ItemKind, LibraryItem, SeasonKey};
use vetrina::report::Report;
use vetrina::secret::{Secret, Secrets};
use vetrina::state::StateStore;
use vetrina::verdicts::Verdicts;

const PREFIX: &str = "vetrina-test-curator-";
const LLM_KEY: &str = "test-llm-key";
const SESSION: &str = "vetrina-test-session";
const BODY_KEYS: [&str; 5] = [
    "model",
    "messages",
    "response_format",
    "max_tokens",
    "temperature",
];

struct Server {
    url: String,
    api_key: String,
}

fn server() -> Option<Server> {
    Some(Server {
        url: std::env::var("VETRINA_E2E_JELLYFIN_URL").ok()?,
        api_key: std::env::var("VETRINA_E2E_JELLYFIN_API_KEY").ok()?,
    })
}

macro_rules! require_server {
    () => {
        match server() {
            Some(server) => server,
            None => {
                eprintln!("VETRINA_E2E_JELLYFIN_URL is not set; skipping");
                return;
            }
        }
    };
}

macro_rules! check {
    ($condition:expr, $($message:tt)+) => {
        if !$condition {
            return Err(format!($($message)+));
        }
    };
}

fn unique() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after 1970")
        .as_millis()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("vetrina-e2e-curator-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).expect("scratch dir");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone)]
struct Seen {
    authorization: Option<String>,
    session: Option<String>,
    body: Value,
}

type Answer = dyn Fn(&Value) -> (u16, String) + Send + Sync;

struct Model {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Model {
    async fn start(answer: impl Fn(&Value) -> (u16, String) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}/v1", listener.local_addr().expect("address"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let answer: Arc<Answer> = Arc::new(answer);
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let answer = Arc::clone(&answer);
                let log = Arc::clone(&log);
                tokio::spawn(async move { serve(stream, &*answer, &log).await });
            }
        });
        Self { url, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("request log").clone()
    }
}

async fn serve(mut stream: TcpStream, answer: &Answer, log: &Mutex<Vec<Seen>>) -> Option<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(at) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let header = |name: &str| {
        head.split("\r\n")
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_owned())
    };
    let length: usize = header("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    while buffer.len() < head_end + length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body: Value = serde_json::from_slice(&buffer[head_end..]).unwrap_or(Value::Null);
    let (status, reply) = answer(&body);
    log.lock().ok()?.push(Seen {
        authorization: header("authorization"),
        session: header("x-opencode-session"),
        body,
    });
    let head = format!(
        "HTTP/1.1 {status} Mock\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        reply.len()
    );
    stream.write_all(head.as_bytes()).await.ok()?;
    stream.write_all(reply.as_bytes()).await.ok()?;
    stream.shutdown().await.ok()
}

fn completion(content: &str) -> (u16, String) {
    let body = json!({
        "id": "mock",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": content },
            "finish_reason": "stop",
        }],
        "usage": { "prompt_tokens": 321, "completion_tokens": 45, "total_tokens": 366 },
    });
    (200, body.to_string())
}

fn listed(body: &Value) -> Vec<(usize, String, String)> {
    let user = body
        .pointer("/messages/1/content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    user.lines()
        .filter_map(|line| {
            let (index, rest) = line.split_once(" | ")?;
            let title = rest.split(" | ").next()?;
            Some((index.parse().ok()?, title.to_owned(), line.to_lowercase()))
        })
        .collect()
}

fn app(server: &Server, scratch: &Scratch, curator: &str) -> App {
    let toml = format!(
        "state_dir = {state:?}\n\n[jellyfin]\nurl = {url:?}\nlibraries = [\"Movies\", \"Shows\"]\n\n\
[[seasons.season]]\nkey = \"christmas\"\nname = \"{PREFIX}christmas\"\nhint = \"Christmas and winter holiday films\"\n\n\
[curator]\nmodel = \"mock-model\"\n{curator}\n\n[curator.headers]\nx-opencode-session = {SESSION:?}\n",
        state = scratch.0.display().to_string(),
        url = server.url,
    );
    let config = Config::from_toml(&toml, Path::new("e2e_curator.toml")).expect("config");
    App::new(
        config,
        Secret::new(server.api_key.clone()),
        Secrets::new(None, Some(Secret::new(LLM_KEY))),
    )
    .expect("app")
}

async fn run(app: &App, job: &str, dry_run: bool) -> Report {
    let job = app.job(job).expect("registered job");
    app.execute(job, dry_run, &Cancel::default()).await
}

async fn titles(client: &Client) -> Vec<LibraryItem> {
    let mut scan = client.scan(&[ItemKind::Movie, ItemKind::Series]);
    let mut items = Vec::new();
    while let Some(item) = scan.next().await.expect("scan") {
        items.push(item);
    }
    items
}

async fn settle(client: &Client, id: CollectionId) {
    for _ in 0..40 {
        let refreshed = client
            .item(id.item_id())
            .await
            .ok()
            .flatten()
            .is_some_and(|item| !item.genres.is_empty());
        if refreshed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
}

async fn shelves(app: &App, prefix: &str) -> Vec<Collection> {
    app.connect(Mode::Live)
        .await
        .expect("connect")
        .collections()
        .await
        .expect("collections")
        .into_iter()
        .filter(|collection| collection.name.starts_with(prefix))
        .collect()
}

#[tokio::test]
async fn classify_degrades_caches_and_writes_verdicts() {
    let server = require_server!();
    let scratch = Scratch::new("classify");
    let flagged = Arc::new(Mutex::new(BTreeSet::new()));
    let record = Arc::clone(&flagged);
    let model = Model::start(move |body| {
        if body.get("response_format").is_some() {
            let refusal = json!({ "error": { "message": "response_format is not supported" } });
            return (400, refusal.to_string());
        }
        let mut answers = Vec::new();
        for (index, title, line) in listed(body) {
            let seasons = if line.contains("christmas") || line.contains("santa") {
                record.lock().expect("flagged").insert(title);
                json!([{ "key": "christmas", "confidence": 0.9 }])
            } else {
                json!([])
            };
            answers.push(json!({ "index": index, "seasons": seasons }));
        }
        answers
            .push(json!({ "index": 999, "seasons": [{ "key": "christmas", "confidence": 1.0 }] }));
        answers.push(json!({ "index": 1, "seasons": [{ "key": "christmas", "confidence": 1.0 }] }));
        answers.push(json!({ "index": 2, "seasons": [{ "key": "easter", "confidence": 1.0 }] }));
        let text = json!({ "titles": answers });
        completion(&format!("Here you go:\n```json\n{text}\n```"))
    })
    .await;
    let app = app(
        &server,
        &scratch,
        &format!(
            "base_url = {:?}\nclassify_batch_size = 10\nmax_tokens = 4000\ntemperature = 0.2",
            model.url
        ),
    );
    let client = app.connect(Mode::DryRun).await.expect("connect");
    let library = titles(&client).await;

    let first = run(&app, "curator.classify", false).await;
    assert!(first.is_ok(), "{first}");
    let seen = model.seen();
    let formats: Vec<&str> = seen
        .iter()
        .map(|request| {
            request
                .body
                .pointer("/response_format/type")
                .and_then(Value::as_str)
                .unwrap_or("none")
        })
        .collect();
    let mut expected = vec!["json_schema", "json_object"];
    expected.extend(std::iter::repeat_n("none", library.len().div_ceil(10)));
    assert_eq!(formats, expected);

    for request in &seen {
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer test-llm-key")
        );
        assert_eq!(request.session.as_deref(), Some(SESSION));
        let body = request.body.as_object().expect("json body");
        assert!(body.keys().all(|key| BODY_KEYS.contains(&key.as_str())));
        let text = request.body.to_string().to_lowercase();
        assert!(!text.contains("/media/"));
        for item in &library {
            let id = item.id.to_string();
            let dashed = format!(
                "{}-{}-{}-{}-{}",
                &id[..8],
                &id[8..12],
                &id[12..16],
                &id[16..20],
                &id[20..]
            );
            assert!(!text.contains(&id) && !text.contains(&dashed));
        }
    }

    let by_name: HashMap<&str, ItemId> = library
        .iter()
        .map(|item| (item.name.as_str(), item.id))
        .collect();
    let expected: BTreeSet<ItemId> = flagged
        .lock()
        .expect("flagged")
        .iter()
        .map(|name| by_name[name.as_str()])
        .collect();
    let state = StateStore::open(&scratch.0).expect("state");
    let verdicts = Verdicts::load(&state)
        .expect("readable verdicts")
        .expect("verdicts written");
    let christmas: BTreeSet<ItemId> = verdicts
        .season(&SeasonKey::parse("christmas").expect("key"))
        .iter()
        .map(|verdict| verdict.item)
        .collect();
    assert!(!expected.is_empty());
    assert_eq!(christmas, expected);

    let live = app.connect(Mode::Live).await.expect("connect");
    let grouped = *expected.first().expect("a christmas title");
    let group = live
        .create_collection(&format!("{PREFIX}group-{}", unique()), &[grouped])
        .await
        .expect("create a collection");
    let second = run(&app, "curator.classify", false).await;
    settle(&live, group).await;
    live.delete_collection(group)
        .await
        .expect("delete the collection");
    assert!(second.is_ok(), "{second}");
    assert_eq!(model.seen().len(), seen.len());
    assert_eq!(second.skipped, library.len() as u64);
    let again = Verdicts::load(&state)
        .expect("readable verdicts")
        .expect("verdicts written");
    assert_eq!(again.seasons, verdicts.seasons);

    let written = std::fs::read(scratch.0.join("verdicts.json")).expect("verdicts file");
    let cache = scratch.0.join("curator/classify.json");
    std::fs::write(&cache, "{ not json").expect("corrupt the cache");
    let corrupt = run(&app, "curator.classify", false).await;
    assert!(
        corrupt
            .errors
            .iter()
            .any(|error| error.contains("curator/classify.json") && error.contains("delete it")),
        "{corrupt}"
    );
    assert_eq!(model.seen().len(), seen.len());
    assert_eq!(
        std::fs::read(scratch.0.join("verdicts.json")).expect("verdicts file"),
        written
    );

    std::fs::remove_file(&cache).expect("drop the cache");
    let capped = self::app(
        &server,
        &scratch,
        &format!(
            "base_url = {:?}\nclassify_batch_size = 10\nmax_requests = 3",
            model.url
        ),
    );
    let rebuilt = run(&capped, "curator.classify", false).await;
    assert!(rebuilt.is_ok(), "{rebuilt}");
    assert_eq!(model.seen().len(), seen.len() + 3);
    let kept = Verdicts::load(&state)
        .expect("readable verdicts")
        .expect("verdicts written");
    assert_eq!(kept.seasons, verdicts.seasons);
}

#[tokio::test]
async fn shelves_replace_last_week_and_survive_bad_answers() {
    let server = require_server!();
    let scratch = Scratch::new("shelves");
    let prefix = format!("{PREFIX}{}-", unique());
    let round = Arc::new(AtomicUsize::new(1));
    let picked: Arc<Mutex<HashMap<String, BTreeSet<String>>>> = Arc::default();
    let model = Model::start({
        let round = Arc::clone(&round);
        let picked = Arc::clone(&picked);
        move |body| {
            let round = round.load(Ordering::SeqCst);
            if round == 0 {
                return completion("I would rather not pick anything this week.");
            }
            let lines: HashMap<usize, String> = listed(body)
                .into_iter()
                .map(|(index, title, _)| (index, title))
                .collect();
            let names = |indexes: &[usize]| -> BTreeSet<String> {
                indexes
                    .iter()
                    .filter_map(|i| lines.get(i).cloned())
                    .collect()
            };
            let snowy = format!("Snowy Nights {round}");
            let minds = format!("Mind Benders {round}");
            let mut picks = picked.lock().expect("picked");
            picks.insert(snowy.clone(), names(&[1, 2, 3, 4]));
            picks.insert(minds.clone(), names(&[5, 6, 7, 8]));
            let minds_titles = if round == 3 {
                json!([5, 5])
            } else {
                json!([5, 6, 7, 7, 8])
            };
            let answer = json!({ "shelves": [
                { "name": "Too Short", "titles": [1, 1] },
                { "name": snowy, "titles": [1, 2, 3, 4, 4, 999] },
                { "name": minds, "titles": minds_titles },
            ] });
            completion(&answer.to_string())
        }
    })
    .await;
    let app = app(
        &server,
        &scratch,
        &format!(
            "base_url = {:?}\nshelf_count = 2\nshelf_min_titles = 3\nshelf_max_titles = 5\nshelf_catalogue_limit = 20\nshelf_prefix = {prefix:?}",
            model.url
        ),
    );
    let outcome = exercise_shelves(&app, &model, &round, &picked, &prefix).await;
    let client = app.connect(Mode::Live).await.expect("connect");
    for shelf in shelves(&app, &prefix).await {
        if shelf.owned {
            client.delete_collection(shelf.id).await.expect("cleanup");
        }
    }
    let left = shelves(&app, &prefix).await;
    outcome.expect("shelves steps");
    assert!(left.is_empty(), "left behind: {left:?}");
}

async fn exercise_shelves(
    app: &App,
    model: &Model,
    round: &AtomicUsize,
    picked: &Mutex<HashMap<String, BTreeSet<String>>>,
    prefix: &str,
) -> Result<(), String> {
    let state = StateStore::open(&app.config().state_dir).map_err(|e| e.to_string())?;
    let dry = run(app, "curator.shelves", true).await;
    check!(dry.is_ok(), "dry run failed: {dry}");
    let planned = dry.changes.iter().filter(|c| c.action == "create").count();
    check!(planned == 2, "dry run planned {planned} shelves: {dry}");
    check!(
        shelves(app, prefix).await.is_empty(),
        "the dry run created a collection"
    );
    check!(
        state
            .load_bytes("curator/shelves.json")
            .map_err(|e| e.to_string())?
            .is_none(),
        "the dry run wrote shelf state"
    );

    let mut previous: Vec<Collection> = Vec::new();
    for week in 1..=3 {
        round.store(week, Ordering::SeqCst);
        let report = run(app, "curator.shelves", false).await;
        check!(report.is_ok(), "week {week} failed: {report}");
        let current = shelves(app, prefix).await;
        let names: BTreeSet<String> = current.iter().map(|c| c.name.clone()).collect();
        let wanted: BTreeSet<String> = match week {
            3 => [
                format!("{prefix}Mind Benders 2"),
                format!("{prefix}Snowy Nights 3"),
            ]
            .into(),
            _ => [
                format!("{prefix}Snowy Nights {week}"),
                format!("{prefix}Mind Benders {week}"),
            ]
            .into(),
        };
        check!(names == wanted, "week {week} shelves are {names:?}");
        for collection in &current {
            check!(collection.owned, "{} is not owned", collection.name);
            let members: BTreeSet<String> = app
                .connect(Mode::Live)
                .await
                .map_err(|e| e.to_string())?
                .collection_members(collection.id)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|member| member.name)
                .collect();
            let shelf = collection.name.trim_start_matches(prefix);
            let expected = picked
                .lock()
                .map_err(|e| e.to_string())?
                .get(shelf)
                .cloned()
                .unwrap_or_default();
            check!(
                members == expected,
                "{shelf} holds {members:?}, expected {expected:?}"
            );
        }
        let carried: BTreeSet<String> = current
            .iter()
            .filter(|new| previous.iter().any(|old| old.id == new.id))
            .map(|collection| collection.name.clone())
            .collect();
        let expected: BTreeSet<String> = match week {
            3 => [format!("{prefix}Mind Benders 2")].into(),
            _ => BTreeSet::new(),
        };
        check!(carried == expected, "week {week} carried {carried:?} over");
        let client = app.connect(Mode::Live).await.map_err(|e| e.to_string())?;
        for collection in &current {
            settle(&client, collection.id).await;
        }
        previous = current;
    }

    round.store(0, Ordering::SeqCst);
    let before = model.seen().len();
    let failed = run(app, "curator.shelves", false).await;
    check!(!failed.is_ok(), "a useless answer did not report an error");
    let asked = model.seen().len() - before;
    check!(
        asked == 2,
        "expected one request and one repair, saw {asked}"
    );
    check!(
        model
            .seen()
            .iter()
            .all(|request| request.session.as_deref() == Some(SESSION)),
        "a model request went out without the configured header"
    );
    let after: BTreeSet<_> = shelves(app, prefix).await.iter().map(|c| c.id).collect();
    let kept: BTreeSet<_> = previous.iter().map(|c| c.id).collect();
    check!(after == kept, "a failed answer changed the shelves");
    Ok(())
}
