use std::time::Instant;

use super::{Body, Fault, Web, actions, json as respond};
use crate::model::ItemId;
use crate::posters::generated;
use crate::report::{Change, Report};
use hyper::Response;
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};

const JOB: &str = "posters.generation";

pub(super) fn settings(web: &Web) -> Result<Value, Fault> {
    let c = &web.config.curator;
    if web.actions
        && !web.dry_run
        && web.config.posters.enabled
        && c.enabled
        && c.image_model.is_none()
    {
        return Ok(json!({"enabled": false, "needs_image_model": true}));
    }
    let Some(setting) = generated::setting(&web.config).filter(|_| !web.dry_run) else {
        return Ok(Value::Null);
    };
    let saved = web
        .state
        .load_opt::<String>(generated::OPT_IN)
        .map_err(|e| Fault::State(e.to_string()))?;
    Ok(json!({
        "enabled": saved.as_ref() == Some(&setting),
        "budget_low": c.max_requests < generated::REQUESTS_PER_POSTER,
        "setting": setting,
        "model": c.model,
        "image_model": c.image_model,
        "host": c.base_url.as_ref().and_then(|base|reqwest::Url::parse(base.as_str()).ok())
            .and_then(|url|url.host_str().map(str::to_string)),
        "image_host": c.image_base_url.as_ref().and_then(|base|reqwest::Url::parse(base.as_str()).ok())
            .and_then(|url|url.host_str().map(str::to_string))
    }))
}

pub(super) fn toggle(web: &Web, body: &[u8]) -> Result<Response<Body>, Fault> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Toggle {
        enabled: bool,
        setting: String,
    }
    let toggle: Toggle = serde_json::from_slice(body)
        .map_err(|_| Fault::BadRequest("invalid poster setting".into()))?;
    if web.dry_run || generated::setting(&web.config).as_ref() != Some(&toggle.setting) {
        return Err(Fault::Forbidden(
            "refresh the dashboard to check the current models",
        ));
    }
    if toggle.enabled && web.config.curator.max_requests < generated::REQUESTS_PER_POSTER {
        return Err(Fault::Forbidden(
            "poster creation needs curator.max_requests of at least 2",
        ));
    }
    let lock = actions::hold(&web.state)?;
    lock.claim(JOB);
    let (started, clock) = (Timestamp::now(), Instant::now());
    if toggle.enabled {
        web.state
            .save(generated::OPT_IN, &toggle.setting)
            .map_err(|e| Fault::State(e.to_string()))?;
    } else {
        web.state
            .remove(generated::OPT_IN)
            .map_err(|e| Fault::State(e.to_string()))?;
    }
    let mut report = Report::new(JOB, false);
    report.change(Change::new(
        if toggle.enabled { "enable" } else { "disable" },
        "AI poster creation",
    ));
    actions::record(&web.state, &web.http, &mut report, started, clock);
    Ok(respond(settings(web)?))
}

pub(super) async fn withdraw(web: &Web, id: ItemId, body: &[u8]) -> Result<Response<Body>, Fault> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Withdraw {
        key: String,
    }
    if web.dry_run {
        return Err(Fault::Forbidden(
            "cannot withdraw a poster during a dry run",
        ));
    }
    let request: Withdraw =
        serde_json::from_slice(body).map_err(|_| Fault::BadRequest("invalid poster key".into()))?;
    let lock = actions::hold(&web.state)?;
    lock.claim(JOB);
    let (started, clock) = (Timestamp::now(), Instant::now());
    let snap = web.snapshot().await?;
    let live = web.live(&snap).await;
    let (title, _) = live
        .catalogue()
        .ok_or_else(|| Fault::Unavailable("Jellyfin is offline".into()))?
        .get(id)
        .ok_or(Fault::NotFound)?;
    let mut art = snap.artwork.as_ref().map_err(Fault::state)?.clone();
    let print = art
        .get_mut(&id)
        .and_then(Option::take)
        .filter(|p| p.key == request.key)
        .ok_or(Fault::BadRequest(
            "the generated poster changed, reload this title".into(),
        ))?;
    web.state
        .save(generated::FILE, &art)
        .map_err(|e| Fault::State(e.to_string()))?;
    // Once the marker is saved the poster is out of rotation, even if cleanup fails.
    let mut report = Report::new(JOB, false);
    let path = print.path(id);
    let warning = web.state.remove(&path).err().map(|error| {
        report.error(format_args!(
            "Poster withdrawn, but could not delete {path}: {error}"
        ));
        format!("Poster withdrawn. Could not delete {path} from the state directory.")
    });
    report.change(Change::new("withdraw", &title.label).item(id));
    actions::record(&web.state, &web.http, &mut report, started, clock);
    Ok(respond(json!({"withdrawn":true, "warning":warning})))
}
