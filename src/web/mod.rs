mod actions;
mod api;
mod data;
mod images;
mod studio;
#[cfg(test)]
mod tests;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use bytes::Bytes;
use http_body_util::Full;
use hyper::header::{
    ALLOW, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, HeaderMap, HeaderValue,
    IF_NONE_MATCH, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};
use tracing::{debug, info};

use crate::app::App;
use crate::config::HttpConfig;
use crate::http::Http;
use crate::jellyfin::Settings;
use crate::model::ItemId;
use crate::posters::store::fnv;
use crate::schedule::Schedule;
use crate::state::StateStore;
use data::{Live, Snapshot};

const MAX_CONNECTIONS: usize = 64;
const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECTION_LIFETIME: Duration = Duration::from_secs(300);
const CLOSE_GRACE: Duration = Duration::from_secs(30);
const MAX_HEADER_BYTES: usize = 16 << 10;
const UPSTREAM_TIMEOUT_SECS: u64 = 15;
const UPSTREAM_CONNECT_SECS: u64 = 5;
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; manifest-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const INDEX_HTML: &[u8] = include_bytes!("assets/index.html");
const APP_CSS: &[u8] = include_bytes!("assets/app.css");
const APP_JS: &[u8] = include_bytes!("assets/app.js");

type Body = Full<Bytes>;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub listen: SocketAddr,
    pub actions: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: SocketAddr::from(([0, 0, 0, 0], 8080)),
            actions: false,
        }
    }
}

#[derive(Debug)]
pub struct Server {
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn start(app: &App, dry_run: bool) -> anyhow::Result<Server> {
    let addr = app.config().web.listen;
    let web = Arc::new(Web::new(app, dry_run)?);
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|error| anyhow!("cannot listen on {addr} for the dashboard: {error}"))?;
    info!(%addr, "dashboard listening");
    Ok(Server {
        task: tokio::spawn(serve(listener, web)),
    })
}

async fn serve(listener: TcpListener, web: Arc<Web>) {
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut connections = JoinSet::new();
    loop {
        let Ok(permit) = Arc::clone(&permits).acquire_owned().await else {
            return;
        };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                debug!(%error, "cannot accept a dashboard connection");
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        while connections.try_join_next().is_some() {}
        let web = Arc::clone(&web);
        connections.spawn(async move {
            let _permit = permit;
            let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                let web = Arc::clone(&web);
                async move { Ok::<_, Infallible>(web.handle(request).await) }
            });
            let mut builder = http1::Builder::new();
            builder
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT)
                .max_buf_size(MAX_HEADER_BYTES)
                .keep_alive(true);
            let mut connection = pin!(builder.serve_connection(TokioIo::new(stream), service));
            tokio::select! {
                _ = connection.as_mut() => {}
                () = sleep(CONNECTION_LIFETIME) => {
                    connection.as_mut().graceful_shutdown();
                    let _ = timeout(CLOSE_GRACE, connection).await;
                }
            }
        });
    }
}

#[derive(Debug, Clone)]
struct JobInfo {
    name: &'static str,
    module: &'static str,
    enabled: bool,
    schedule: Option<Schedule>,
}

pub(crate) struct Web {
    config: Arc<crate::config::Config>,
    state: StateStore,
    settings: Settings,
    http: Http,
    work: Http,
    remote: reqwest::Client,
    jobs: Vec<JobInfo>,
    dry_run: bool,
    actions: bool,
    pools: actions::Shared,
    snapshot: Mutex<Option<Arc<Snapshot>>>,
    live: Mutex<Option<Arc<Live>>>,
}

impl Web {
    pub(crate) fn new(app: &App, dry_run: bool) -> anyhow::Result<Self> {
        let config = app.shared_config();
        let http = app.redacting(Http::new(&HttpConfig {
            timeout_secs: config.http.timeout_secs.min(UPSTREAM_TIMEOUT_SECS),
            connect_timeout_secs: config.http.connect_timeout_secs.min(UPSTREAM_CONNECT_SECS),
            retries: 0,
        })?);
        let work = app.redacting(Http::new(&config.http)?);
        let remote = crate::remote::client()?;
        let jobs = app
            .jobs()
            .iter()
            .map(|job| JobInfo {
                name: job.spec.name(),
                module: job.module,
                enabled: job.enabled,
                schedule: job.spec.schedule().cloned(),
            })
            .collect();
        Ok(Self {
            dry_run: dry_run || config.dry_run,
            actions: config.web.actions,
            config,
            state: app.state().clone(),
            settings: app.settings(),
            http,
            work,
            remote,
            jobs,
            pools: actions::Shared::default(),
            snapshot: Mutex::new(None),
            live: Mutex::new(None),
        })
    }

    pub(crate) async fn handle<B>(&self, request: Request<B>) -> Response<Body>
    where
        B: hyper::body::Body,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let outcome = match *request.method() {
            Method::GET | Method::HEAD => {
                let uri = request.uri();
                self.route(uri.path(), uri.query().unwrap_or(""), request.headers())
                    .await
            }
            Method::POST if self.actions => actions::act(self, request).await,
            _ => Err(Fault::Method),
        };
        let mut response = outcome.unwrap_or_else(|fault| fault.into_response(&self.http));
        let headers = response.headers_mut();
        headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
        headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
        response
    }

    async fn route(
        &self,
        path: &str,
        query: &str,
        headers: &HeaderMap,
    ) -> Result<Response<Body>, Fault> {
        let segments: Vec<&str> = path.split('/').skip(1).collect();
        match segments.as_slice() {
            [""] => Ok(asset(INDEX_HTML, "text/html; charset=utf-8", headers)),
            ["logo-light.svg"] => Ok(asset(
                include_bytes!("assets/logo-light.svg"),
                "image/svg+xml",
                headers,
            )),
            ["logo-dark.svg"] => Ok(asset(
                include_bytes!("assets/logo-dark.svg"),
                "image/svg+xml",
                headers,
            )),
            ["favicon.svg"] => Ok(asset(
                include_bytes!("assets/favicon.svg"),
                "image/svg+xml",
                headers,
            )),
            ["app.css"] => Ok(asset(APP_CSS, "text/css; charset=utf-8", headers)),
            ["app.js"] => Ok(asset(APP_JS, "text/javascript; charset=utf-8", headers)),
            ["manifest.webmanifest"] => Ok(asset(
                include_bytes!("assets/manifest.webmanifest"),
                "application/manifest+json",
                headers,
            )),
            ["icon-192.png"] => Ok(asset(
                include_bytes!("assets/icon-192.png"),
                "image/png",
                headers,
            )),
            ["icon-512.png"] => Ok(asset(
                include_bytes!("assets/icon-512.png"),
                "image/png",
                headers,
            )),
            ["icon-maskable-512.png"] => Ok(asset(
                include_bytes!("assets/icon-maskable-512.png"),
                "image/png",
                headers,
            )),
            ["apple-touch-icon.png"] => Ok(asset(
                include_bytes!("assets/apple-touch-icon.png"),
                "image/png",
                headers,
            )),
            ["api", "overview"] => api::overview(self).await.map(json),
            ["api", "seasons"] => api::seasons(self).await.map(json),
            ["api", "curator"] => api::curator(self, query).await.map(json),
            ["api", "activity"] => api::activity(self, query).await.map(json),
            ["api", "titles"] => api::titles(self).await.map(json),
            ["api", "titles", id] => api::title(self, item_id(id)?).await.map(json),
            ["api", "pools"] => Ok(json(actions::progress(self))),
            ["img", "poster", id] => images::poster(self, item_id(id)?, query).await,
            ["img", "original", id] => images::original(self, item_id(id)?).await,
            ["img", "remote", key] => images::remote(self, key, query).await,
            _ => Err(Fault::NotFound),
        }
    }

    async fn snapshot(&self) -> Result<Arc<Snapshot>, Fault> {
        let mut held = self.snapshot.lock().await;
        let stamp = data::Stamp::of(&self.state);
        if let Some(current) = held.as_ref().filter(|current| current.stamp == stamp) {
            return Ok(Arc::clone(current));
        }
        let state = self.state.clone();
        let rules = crate::posters::effective(&self.config.posters, &state)
            .map_err(|e| Fault::State(e.to_string()))?;
        let fingerprint = crate::posters::rules(&rules).fingerprint();
        let amp = rules.alternativemovieposters.enabled;
        let loaded = tokio::task::spawn_blocking(move || {
            Snapshot::load(&state, stamp, &fingerprint, rules.provider_priority, amp)
        })
        .await
        .map_err(|_| Fault::Unavailable("vetrina is shutting down".into()))?;
        let loaded = Arc::new(loaded);
        *held = Some(Arc::clone(&loaded));
        Ok(loaded)
    }

    async fn live(&self, snapshot: &Snapshot) -> Arc<Live> {
        let mut held = self.live.lock().await;
        if let Some(current) = held
            .as_ref()
            .filter(|current| current.fresh_for(&snapshot.stamp))
        {
            return Arc::clone(current);
        }
        let fetched = Arc::new(
            Live::fetch(
                &self.http,
                &self.settings,
                &self.state,
                &self.config.posters.skip_tag,
                snapshot,
            )
            .await,
        );
        *held = Some(Arc::clone(&fetched));
        fetched
    }
}

#[derive(Debug)]
enum Fault {
    NotFound,
    Method,
    BadRequest(&'static str),
    State(String),
    Unavailable(String),
    Upstream(String),
    Forbidden(&'static str),
    Busy(Option<String>),
}

impl Fault {
    fn state(error: &String) -> Self {
        Self::State(format!("cannot read vetrina's state: {error}"))
    }

    fn into_response(self, http: &Http) -> Response<Body> {
        let mut busy = None;
        let (status, message) = match self {
            Self::NotFound => (StatusCode::NOT_FOUND, "not found".to_owned()),
            Self::Method => (
                StatusCode::METHOD_NOT_ALLOWED,
                "the dashboard is read-only: only GET and HEAD are allowed".to_owned(),
            ),
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, message.to_owned()),
            Self::State(message) => (StatusCode::INTERNAL_SERVER_ERROR, message),
            Self::Unavailable(message) => (StatusCode::SERVICE_UNAVAILABLE, message),
            Self::Upstream(message) => (StatusCode::BAD_GATEWAY, message),
            Self::Forbidden(message) => (StatusCode::FORBIDDEN, message.to_owned()),
            Self::Busy(holder) => {
                let message = match &holder {
                    Some(job) => format!("{job} is running; try again when it finishes"),
                    None => "another vetrina job is running; try again when it finishes".to_owned(),
                };
                busy = Some(holder);
                (StatusCode::CONFLICT, message)
            }
        };
        let mut body = json!({ "error": http.redact_text(&message) });
        if let (Some(holder), Some(fields)) = (busy, body.as_object_mut()) {
            fields.insert("busy".into(), json!(holder));
        }
        let mut response = json(body);
        *response.status_mut() = status;
        if status == StatusCode::METHOD_NOT_ALLOWED {
            response
                .headers_mut()
                .insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
        }
        response
    }
}

fn json(value: Value) -> Response<Body> {
    let body = serde_json::to_vec(&value).unwrap_or_default();
    let mut response = Response::new(Full::new(Bytes::from(body)));
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn asset(body: &'static [u8], content_type: &'static str, headers: &HeaderMap) -> Response<Body> {
    let tag = format!("\"{:016x}\"", fnv(body));
    let unchanged = headers
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|candidate| candidate.trim() == tag));
    let mut response = if unchanged {
        let mut response = Response::new(Full::new(Bytes::new()));
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        response
    } else {
        Response::new(Full::new(Bytes::from_static(body)))
    };
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(tag) = HeaderValue::from_str(&tag) {
        headers.insert(ETAG, tag);
    }
    response
}

fn item_id(text: &str) -> Result<ItemId, Fault> {
    if text.len() != 32 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Fault::NotFound);
    }
    ItemId::parse(text).map_err(|_| Fault::NotFound)
}

fn param<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('=').or(Some((pair, ""))))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}
