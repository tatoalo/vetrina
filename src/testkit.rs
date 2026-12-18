use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::config::{BaseUrl, HttpConfig};
use crate::http::{Http, RetryPolicy};
use crate::jellyfin::{Client, Mode, Settings};
use crate::secret::Secret;
use crate::state::StateStore;

pub const MOVIES: &str = "10000000000000000000000000000001";
pub const SHOWS: &str = "10000000000000000000000000000002";
pub const YOUTUBE: &str = "10000000000000000000000000000003";
pub const MOVIE_A: &str = "20000000000000000000000000000001";
pub const MOVIE_B: &str = "20000000000000000000000000000002";
pub const MOVIE_C: &str = "20000000000000000000000000000003";
pub const SERIES_A: &str = "20000000000000000000000000000004";
pub const VIDEO: &str = "30000000000000000000000000000001";
pub const USER_BOXSET: &str = "40000000000000000000000000000001";
pub const NEW_BOXSET: &str = "40000000000000000000000000000002";
pub const PRIVATE: &str = "10000000000000000000000000000004";
pub const NESTED: &str = "30000000000000000000000000000002";

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn param(&self, key: &str) -> Option<String> {
        reqwest::Url::parse(&format!("http://mock/?{}", self.query))
            .ok()?
            .query_pairs()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.into_owned())
    }
}

pub struct Reply {
    status: u16,
    body: Vec<u8>,
}

impl Reply {
    pub fn json(value: Value) -> Self {
        Self {
            status: 200,
            body: value.to_string().into_bytes(),
        }
    }

    pub fn html(body: &str) -> Self {
        Self {
            status: 200,
            body: body.as_bytes().to_vec(),
        }
    }

    pub fn status(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
        }
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }
}

type Handler = dyn Fn(&Request) -> Reply + Send + Sync;

pub struct MockServer {
    url: String,
    log: Arc<Mutex<Vec<Request>>>,
}

impl MockServer {
    pub async fn start(handler: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("address"));
        let log = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let server_log = Arc::clone(&log);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                let log = Arc::clone(&server_log);
                tokio::spawn(async move { serve(stream, &*handler, &log).await });
            }
        });
        Self { url, log }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn requests(&self) -> Vec<Request> {
        self.log.lock().expect("request log").clone()
    }
}

async fn serve(mut stream: TcpStream, handler: &Handler, log: &Mutex<Vec<Request>>) -> Option<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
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
    let mut lines = head.split("\r\n");
    let mut start = lines.next()?.split(' ');
    let method = start.next()?.to_owned();
    let target = start.next()?.to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_owned(), value.trim().to_owned()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body_len = buffer.len() - head_end;
    while body_len < length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        body_len += read;
    }
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let request = Request {
        method,
        path: path.to_owned(),
        query: query.to_owned(),
        headers,
        body: buffer[head_end..].to_vec(),
    };
    let reply = handler(&request);
    log.lock().ok()?.push(request);
    let head = format!(
        "HTTP/1.1 {} Mock\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        reply.status,
        reply.body.len()
    );
    stream.write_all(head.as_bytes()).await.ok()?;
    stream.write_all(&reply.body).await.ok()?;
    stream.shutdown().await.ok()
}

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "vetrina-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn item(id: &str, name: &str, kind: &str, root: &str) -> Value {
    let path = if kind == "BoxSet" {
        format!("{root}/{name} [boxset]")
    } else {
        format!("{root}/{name}")
    };
    json!({
        "Id": id,
        "Name": name,
        "Type": kind,
        "Path": path,
        "DateCreated": "2026-12-17T11:05:10.0456011Z",
        "ImageTags": { "Primary": "tag" },
    })
}

fn catalog() -> Vec<(&'static str, Value)> {
    vec![
        (MOVIES, item(MOVIE_A, "Alpha", "Movie", "/media/movies")),
        (MOVIES, item(MOVIE_B, "Bravo", "Movie", "/media/movies")),
        (MOVIES, item(MOVIE_C, "Charlie", "Movie", "/media/movies")),
        (
            MOVIES,
            item(NESTED, "Hidden", "Movie", "/media/movies/private"),
        ),
        (SHOWS, item(SERIES_A, "Delta", "Series", "/media/shows")),
        (YOUTUBE, item(VIDEO, "Clip", "Movie", "/media/youtube")),
        (
            "",
            item(USER_BOXSET, "Theirs", "BoxSet", "/config/data/collections"),
        ),
        (
            "",
            item(NEW_BOXSET, "Ours", "BoxSet", "/config/data/collections"),
        ),
    ]
}

#[derive(Default)]
struct Fake {
    deleted: HashSet<String>,
    created_at: Option<String>,
}

pub fn fake_jellyfin() -> impl Fn(&Request) -> Reply + Send + Sync + 'static {
    let fake = Mutex::new(Fake::default());
    move |request| respond(request, &fake)
}

fn current(fake: &Mutex<Fake>) -> Vec<(&'static str, Value)> {
    let fake = fake.lock().expect("fake state");
    catalog()
        .into_iter()
        .filter(|(_, item)| {
            item["Id"]
                .as_str()
                .is_some_and(|id| !fake.deleted.contains(id))
        })
        .map(|(library, mut item)| {
            if let Some(at) = fake
                .created_at
                .as_ref()
                .filter(|_| item["Id"] == NEW_BOXSET)
            {
                item["DateCreated"] = json!(at);
            }
            (library, item)
        })
        .collect()
}

fn respond(request: &Request, fake: &Mutex<Fake>) -> Reply {
    let segments: Vec<&str> = request.path.trim_matches('/').split('/').collect();
    match (request.method.as_str(), segments.as_slice()) {
        ("GET", ["System", "Info"]) => {
            Reply::json(json!({ "ServerName": "mock", "Version": "12.4.0", "Id": "mock" }))
        }
        ("GET", ["Library", "VirtualFolders"]) => Reply::json(json!([
            { "Name": "Movies", "ItemId": MOVIES, "CollectionType": "movies", "Locations": ["/media/movies"] },
            { "Name": "Shows", "ItemId": SHOWS, "CollectionType": "tvshows", "Locations": ["/media/shows"] },
            { "Name": "YouTube", "ItemId": YOUTUBE, "CollectionType": "movies", "Locations": ["/media/youtube"] },
            { "Name": "Private", "ItemId": PRIVATE, "CollectionType": "movies", "Locations": ["/media/movies/private"] },
        ])),
        ("GET", ["Environment", "DirectoryContents"]) => Reply::json(json!([])),
        ("GET", ["Items", _, "Images"]) => Reply::json(json!([
            { "ImageType": "Primary", "Path": "/config/metadata/poster.jpg" },
        ])),
        ("GET", ["Users"]) => Reply::json(json!([
            { "Id": "50000000000000000000000000000001", "Name": "admin", "Policy": { "IsAdministrator": true } },
        ])),
        ("GET", ["Items"]) => {
            let items: Vec<Value> = match (request.param("ids"), request.param("parentId")) {
                (Some(ids), _) => current(fake)
                    .into_iter()
                    .map(|(_, item)| item)
                    .filter(|item| ids.split(',').any(|id| item["Id"] == id))
                    .collect(),
                (None, Some(parent)) => current(fake)
                    .into_iter()
                    .filter(|(library, _)| *library == parent)
                    .map(|(_, item)| item)
                    .collect(),
                (None, None) if request.param("includeItemTypes").as_deref() == Some("BoxSet") => {
                    let created = fake.lock().expect("fake state").created_at.is_some();
                    current(fake)
                        .into_iter()
                        .map(|(_, item)| item)
                        .filter(|item| item["Type"] == "BoxSet")
                        .filter(|item| created || item["Id"] != NEW_BOXSET)
                        .collect()
                }
                (None, None) => Vec::new(),
            };
            let start: usize = request
                .param("startIndex")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let limit: usize = request
                .param("limit")
                .and_then(|s| s.parse().ok())
                .unwrap_or(100);
            let page: Vec<Value> = items.into_iter().skip(start).take(limit).collect();
            Reply::json(json!({ "Items": page, "TotalRecordCount": 0, "StartIndex": start }))
        }
        ("POST", ["Collections"]) => {
            let mut fake = fake.lock().expect("fake state");
            fake.created_at = Some(jiff::Timestamp::now().to_string());
            fake.deleted.remove(NEW_BOXSET);
            Reply::json(json!({ "Id": NEW_BOXSET }))
        }
        ("DELETE", ["Items", id]) => {
            fake.lock()
                .expect("fake state")
                .deleted
                .insert((*id).to_owned());
            Reply::status(204)
        }
        ("POST" | "DELETE", _) => Reply::status(204),
        _ => Reply::status(404),
    }
}

pub async fn client(server: &MockServer, state: &TempDir, mode: Mode) -> Client {
    let http = Http::new(&HttpConfig::default())
        .expect("http client")
        .with_policy(RetryPolicy {
            retries: 0,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(1),
        });
    let settings = Settings {
        url: BaseUrl::parse(server.url()).expect("mock url"),
        api_key: Secret::new("test-key"),
        libraries: vec!["Movies".into(), "Shows".into()],
        concurrency: 2,
        page_size: 2,
    };
    let state = StateStore::open(state.path()).expect("state dir");
    Client::connect(http, settings, mode, &state)
        .await
        .expect("connect to the mock server")
}
