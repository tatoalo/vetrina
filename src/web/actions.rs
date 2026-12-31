use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use http_body_util::{BodyExt, Limited};
use hyper::header::{HOST, HeaderMap, ORIGIN};
use hyper::{Request, Response, StatusCode};
use jiff::Timestamp;
use serde_json::{Value, json};
use tracing::info;

use super::api::{sources, stamp};
use super::data::key_text;
use super::{Body, Fault, Web, item_id, json as respond};
use crate::config::Config;
use crate::http::Http;
use crate::jellyfin::{self, Client, Mode, Settings};
use crate::journal::{self, Run, Trigger};
use crate::model::ItemId;
use crate::posters::store::{BLACKLIST_FILE, Blacklist};
use crate::posters::{
    self, BLACKLIST_JOB, NEXT_JOB, NextError, POOLS_JOB, Refreshed, Sources, amp,
};
use crate::report::{Change, Report, describe};
use crate::state::{Lock, StateError, StateLock, StateStore};

const MAX_BODY: usize = 1024;

#[derive(Debug, Default)]
pub(super) struct Progress {
    running: bool,
    done: usize,
    total: usize,
    current: Option<String>,
    started: Option<Timestamp>,
    finished: Option<Timestamp>,
    result: Option<Refreshed>,
}

pub(super) type Shared = Arc<Mutex<Progress>>;

fn held(shared: &Shared) -> MutexGuard<'_, Progress> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn progress(web: &Web) -> Value {
    let progress = held(&web.pools);
    let tz = web.config.timezone.tz();
    json!({
        "running": progress.running,
        "done": progress.done,
        "total": progress.total,
        "current": progress.current,
        "started": progress.started.map(|at| stamp(at, tz)),
        "finished": progress.finished.map(|at| stamp(at, tz)),
        "result": progress.result.map(|result| json!({
            "pools": result.pools,
            "posters": result.posters,
            "aside": result.aside,
            "errors": result.errors,
        })),
    })
}

pub(super) async fn act<B>(web: &Web, request: Request<B>) -> Result<Response<Body>, Fault>
where
    B: hyper::body::Body,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let segments: Vec<&str> = request.uri().path().split('/').skip(1).collect();
    enum Action {
        Pools,
        Priority,
        Sources,
        Generation,
        Refresh(ItemId),
        Withdraw(ItemId),
        Next(ItemId),
        Blacklist(ItemId),
    }
    let target = match segments.as_slice() {
        ["api", "pools"] => Action::Pools,
        ["api", "priority"] => Action::Priority,
        ["api", "sources"] => Action::Sources,
        ["api", "generation"] => Action::Generation,
        ["api", "titles", id, "pool"] => Action::Refresh(item_id(id)?),
        ["api", "titles", id, "withdraw"] => Action::Withdraw(item_id(id)?),
        ["api", "titles", id, "next"] => Action::Next(item_id(id)?),
        ["api", "titles", id, "blacklist"] => Action::Blacklist(item_id(id)?),
        _ => return Err(Fault::Method),
    };
    guard(request.headers())?;
    let body = Limited::new(request.into_body(), MAX_BODY)
        .collect()
        .await
        .map_err(|_| Fault::Forbidden("an action takes no body larger than 1 KiB"))?;
    match target {
        Action::Pools => start(web),
        Action::Priority => save_priority(web, &body.to_bytes()).await,
        Action::Sources => switch_sources(web, &body.to_bytes()),
        Action::Generation => super::studio::toggle(web, &body.to_bytes()),
        Action::Refresh(id) => refresh_title(web, id).await,
        Action::Withdraw(id) => super::studio::withdraw(web, id, &body.to_bytes()).await,
        Action::Next(id) => choose_next(web, id, &body.to_bytes()).await,
        Action::Blacklist(id) => set_blacklist(web, id, &body.to_bytes()).await,
    }
}

fn guard(headers: &HeaderMap) -> Result<(), Fault> {
    if headers
        .get("x-vetrina-action")
        .is_none_or(|value| value != "1")
    {
        return Err(Fault::Forbidden(
            "an action needs the header X-Vetrina-Action: 1",
        ));
    }
    if headers
        .get("sec-fetch-site")
        .is_some_and(|value| value != "same-origin")
    {
        return Err(Fault::Forbidden(
            "actions are taken only from the dashboard's own pages",
        ));
    }
    if let Some(origin) = headers.get(ORIGIN) {
        let host = headers.get(HOST).and_then(|value| value.to_str().ok());
        let matching = origin
            .to_str()
            .ok()
            .zip(host)
            .is_some_and(|(origin, host)| same_origin(origin, host));
        if !matching {
            return Err(Fault::Forbidden(
                "actions are taken only from the dashboard's own address",
            ));
        }
    }
    Ok(())
}

fn same_origin(origin: &str, host: &str) -> bool {
    if host.is_empty() || host.contains(['/', '\\', '@', '?', '#']) {
        return false;
    }
    let Ok(origin) = reqwest::Url::parse(origin) else {
        return false;
    };
    reqwest::Url::parse(&format!("{}://{host}", origin.scheme()))
        .is_ok_and(|host| host.origin() == origin.origin())
}

pub(super) fn hold(state: &StateStore) -> Result<StateLock, Fault> {
    match state.try_lock(Lock::Jobs) {
        Ok(lock) => {
            lock.claim(POOLS_JOB);
            Ok(lock)
        }
        Err(StateError::Locked { .. }) => Err(Fault::Busy(state.holder(Lock::Jobs))),
        Err(error) => Err(Fault::State(format!(
            "cannot take the job lock: {}",
            describe(&error)
        ))),
    }
}

async fn connect(
    http: &Http,
    settings: &Settings,
    state: &StateStore,
) -> Result<Client, jellyfin::Error> {
    connect_mode(http, settings, state, Mode::DryRun).await
}

async fn connect_mode(
    http: &Http,
    settings: &Settings,
    state: &StateStore,
    mode: Mode,
) -> Result<Client, jellyfin::Error> {
    Client::connect(http.clone(), settings.clone(), mode, state).await
}

pub(super) fn record(
    state: &StateStore,
    http: &Http,
    report: &mut Report,
    started: Timestamp,
    clock: Instant,
) {
    report.duration = clock.elapsed();
    info!("{}", report.summary());
    journal::record(
        state,
        Run::new(report, started, Trigger::Dashboard, |text| {
            http.redact_text(text)
        }),
    );
}

async fn choose_next(web: &Web, id: ItemId, body: &[u8]) -> Result<Response<Body>, Fault> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Next {
        key: Option<String>,
        #[serde(default)]
        apply: bool,
    }
    if web.dry_run {
        return Err(Fault::Forbidden(
            "the next poster cannot change during a dry run",
        ));
    }
    let request: Next = serde_json::from_slice(body)
        .map_err(|_| Fault::BadRequest("invalid next poster".into()))?;
    let lock = hold(&web.state)?;
    lock.claim(NEXT_JOB);
    let (started, clock) = (Timestamp::now(), Instant::now());
    let mut report = Report::new(NEXT_JOB, false);
    let mode = if request.apply {
        Mode::Live
    } else {
        Mode::DryRun
    };
    let outcome = match connect_mode(&web.http, &web.settings, &web.state, mode).await {
        Ok(client) => {
            posters::choose_next(
                &client,
                &web.state,
                &web.config.posters,
                !web.dry_run,
                posters::NextRequest {
                    id,
                    key: request.key.as_deref(),
                    apply: request.apply,
                },
                &mut report,
            )
            .await
        }
        Err(error) => Err(NextError::Jellyfin(error)),
    };
    let answer = match outcome {
        Ok(change) => Ok(respond(json!({
            "next": change.key,
            "applied": change.applied,
        }))),
        Err(NextError::NotFound) => Err(Fault::NotFound),
        Err(NextError::Invalid(message)) => Err(Fault::BadRequest(message)),
        Err(NextError::Apply(message)) => Err(Fault::Upstream(message)),
        Err(NextError::Jellyfin(error)) => {
            let text = format!("cannot choose the next poster: {}", describe(&error));
            report.error(&text);
            Err(match error {
                jellyfin::Error::State(_) => Fault::State(text),
                _ => Fault::Upstream(text),
            })
        }
        Err(NextError::State(error)) => Err(Fault::State(error.to_string())),
    };
    record(&web.state, &web.http, &mut report, started, clock);
    answer
}

async fn set_blacklist(web: &Web, id: ItemId, body: &[u8]) -> Result<Response<Body>, Fault> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct BlacklistChange {
        key: String,
        blacklisted: bool,
    }
    if web.dry_run {
        return Err(Fault::Forbidden(
            "posters cannot be blacklisted during a dry run",
        ));
    }
    let change: BlacklistChange = serde_json::from_slice(body)
        .map_err(|_| Fault::BadRequest("invalid blacklist change".into()))?;
    let lock = hold(&web.state)?;
    lock.claim(BLACKLIST_JOB);
    let (started, clock) = (Timestamp::now(), Instant::now());
    let snap = web.snapshot().await?;
    let live = web.live(&snap).await;
    let label = live
        .catalogue()
        .and_then(|catalogue| catalogue.get(id))
        .map(|(title, _)| title.label.clone())
        .unwrap_or_else(|| id.to_string());
    let mut blacklist = web
        .state
        .load::<Blacklist>(BLACKLIST_FILE)
        .map_err(|error| Fault::State(format!("cannot read the poster blacklist: {error}")))?;
    let (url, detail) = if change.blacklisted {
        let pool = snap.pools().get(&id).ok_or_else(|| {
            Fault::BadRequest("this title has no poster pool yet; refresh it first".into())
        })?;
        let poster = pool
            .all()
            .find(|poster| key_text(&poster.url).eq_ignore_ascii_case(&change.key))
            .ok_or_else(|| {
                Fault::BadRequest("that poster is no longer in the pool; refresh this title".into())
            })?;
        (poster.url.clone(), poster.describe())
    } else {
        let poster = snap
            .blacklisted(id)
            .iter()
            .find(|poster| key_text(&poster.url).eq_ignore_ascii_case(&change.key))
            .ok_or_else(|| {
                Fault::BadRequest("that poster is not blacklisted; reload this title".into())
            })?;
        (poster.url.clone(), poster.describe())
    };
    if change.blacklisted {
        blacklist.items.entry(id).or_default().insert(url);
    } else if let Some(urls) = blacklist.items.get_mut(&id) {
        urls.remove(&url);
        if urls.is_empty() {
            blacklist.items.remove(&id);
        }
    }
    web.state
        .save(BLACKLIST_FILE, &blacklist)
        .map_err(|error| Fault::State(format!("cannot save the poster blacklist: {error}")))?;
    let mut report = Report::new(BLACKLIST_JOB, false);
    report.change(
        Change::new(
            if change.blacklisted {
                "blacklist"
            } else {
                "unblacklist"
            },
            label,
        )
        .item(id)
        .detail(detail),
    );
    record(&web.state, &web.http, &mut report, started, clock);
    Ok(respond(json!({
        "key": change.key,
        "blacklisted": change.blacklisted,
    })))
}

async fn refresh_title(web: &Web, id: ItemId) -> Result<Response<Body>, Fault> {
    let _lock = hold(&web.state)?;
    let (started, clock) = (Timestamp::now(), Instant::now());
    let mut report = Report::new(POOLS_JOB, web.dry_run);
    let outcome = match connect(&web.http, &web.settings, &web.state).await {
        Ok(client) => {
            posters::refresh_title(
                &client,
                &web.state,
                &web.config.posters,
                !web.dry_run,
                id,
                &mut report,
            )
            .await
        }
        Err(error) => Err(error),
    };
    let answer = match outcome {
        Ok(None) => return Err(Fault::NotFound),
        Ok(Some(rebuilt)) => Ok(respond(json!({
            "posters": rebuilt.posters,
            "aside": rebuilt.aside,
            "was": rebuilt.was,
        }))),
        Err(error) => {
            let text = format!("cannot refresh the poster pool: {}", describe(&error));
            report.error(&text);
            Err(match error {
                jellyfin::Error::State(_) => Fault::State(text),
                _ => Fault::Upstream(text),
            })
        }
    };
    record(&web.state, &web.http, &mut report, started, clock);
    answer
}

struct Everything {
    config: Arc<Config>,
    state: StateStore,
    settings: Settings,
    http: Http,
    work: Http,
    dry_run: bool,
    progress: Shared,
}

fn start(web: &Web) -> Result<Response<Body>, Fault> {
    let lock = hold(&web.state)?;
    *held(&web.pools) = Progress {
        running: true,
        started: Some(Timestamp::now()),
        ..Progress::default()
    };
    let everything = Everything {
        config: Arc::clone(&web.config),
        state: web.state.clone(),
        settings: web.settings.clone(),
        http: web.http.clone(),
        work: web.work.clone(),
        dry_run: web.dry_run,
        progress: Arc::clone(&web.pools),
    };
    tokio::spawn(everything.refresh(lock));
    let mut response = respond(json!({ "started": true }));
    *response.status_mut() = StatusCode::ACCEPTED;
    Ok(response)
}

impl Everything {
    async fn refresh(self, lock: StateLock) {
        let (started, clock) = (Timestamp::now(), Instant::now());
        info!("the dashboard started a refresh of every poster pool");
        let mut report = Report::new(POOLS_JOB, self.dry_run);
        let outcome = match connect(&self.work, &self.settings, &self.state).await {
            Ok(client) => {
                posters::refresh_all(
                    &client,
                    &self.state,
                    &self.config.posters,
                    !self.dry_run,
                    &mut report,
                    |done, total, current| {
                        let mut progress = held(&self.progress);
                        progress.done = done;
                        progress.total = total;
                        progress.current = current.map(str::to_owned);
                    },
                    || false,
                )
                .await
            }
            Err(error) => Err(error),
        };
        let result = outcome.unwrap_or_else(|error| {
            report.error(format_args!(
                "cannot refresh the poster pools: {}",
                describe(&error)
            ));
            Refreshed {
                errors: report.errors.len(),
                ..Refreshed::default()
            }
        });
        record(&self.state, &self.http, &mut report, started, clock);
        drop(lock);
        let mut progress = held(&self.progress);
        progress.running = false;
        progress.current = None;
        progress.finished = Some(Timestamp::now());
        progress.result = Some(result);
    }
}

async fn save_priority(web: &Web, body: &[u8]) -> Result<Response<Body>, Fault> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Order {
        previous: Vec<String>,
        priority: Option<Vec<String>>,
    }
    if web.dry_run {
        return Err(Fault::Forbidden("priority cannot change during a dry run"));
    }
    let order: Order = serde_json::from_slice(body)
        .map_err(|_| Fault::BadRequest("invalid provider order".into()))?;
    let lock = hold(&web.state)?;
    lock.claim("posters.priority");
    let (started, clock) = (Timestamp::now(), Instant::now());
    let snap = web.snapshot().await?;
    if order.previous != snap.priority {
        return Err(Fault::BadRequest(
            "the order changed, refresh before saving".into(),
        ));
    }
    let config = &web.config.posters;
    let known = snap.providers(config);
    let result = if let Some(priority) = order.priority {
        if priority.len() != known.len() || known.iter().any(|name| !priority.contains(name)) {
            return Err(Fault::BadRequest(
                "choose each available source exactly once".into(),
            ));
        }
        web.state
            .save(posters::PRIORITY_FILE, &priority)
            .map_err(|e| Fault::State(e.to_string()))?;
        priority
    } else {
        web.state
            .remove(posters::PRIORITY_FILE)
            .map_err(|e| Fault::State(e.to_string()))?;
        config.provider_priority.clone()
    };
    let mut report = Report::new("posters.priority", false);
    report.change(Change::new("priority", "Poster providers").detail(result.join(" → ")));
    record(&web.state, &web.http, &mut report, started, clock);
    Ok(respond(json!({"priority":result})))
}

fn switch_sources(web: &Web, body: &[u8]) -> Result<Response<Body>, Fault> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Switch {
        alternativemovieposters: bool,
    }
    if web.dry_run {
        return Err(Fault::Forbidden(
            "poster sources cannot change during a dry run",
        ));
    }
    let switch: Switch = serde_json::from_slice(body)
        .map_err(|_| Fault::BadRequest("invalid poster source".into()))?;
    let lock = hold(&web.state)?;
    lock.claim("posters.sources");
    let (started, clock) = (Timestamp::now(), Instant::now());
    let enabled = switch.alternativemovieposters;
    let configured = web.config.posters.alternativemovieposters.enabled;
    let mut saved: Sources = web.state.load(posters::SOURCES_FILE).unwrap_or_default();
    if enabled == configured {
        saved.remove(amp::KEY);
    } else {
        saved.insert(amp::KEY.to_owned(), enabled);
    }
    if saved.is_empty() {
        web.state.remove(posters::SOURCES_FILE).map(drop)
    } else {
        web.state.save(posters::SOURCES_FILE, &saved)
    }
    .map_err(|e| Fault::State(e.to_string()))?;
    let mut report = Report::new("posters.sources", false);
    report.change(Change::new(
        if enabled { "enable" } else { "disable" },
        amp::PROVIDER,
    ));
    record(&web.state, &web.http, &mut report, started, clock);
    Ok(respond(sources(enabled, configured)))
}
