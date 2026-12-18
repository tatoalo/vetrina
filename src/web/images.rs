use bytes::{Bytes, BytesMut};
use http_body_util::Full;
use hyper::Response;
use hyper::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderValue};

use super::{Body, Fault, Web, param};
use crate::model::{CollectionId, ImageType, ItemId};
use crate::posters::store::Store;
use crate::report::describe;

const WIDTHS: [u32; 3] = [160, 320, 640];
const DEFAULT_WIDTH: u32 = 320;
const IMAGE_LIMIT: usize = 8 << 20;
const IMAGE_TYPES: [&str; 5] = [
    "image/jpeg",
    "image/png",
    "image/webp",
    "image/gif",
    "image/avif",
];
const TAGGED_CACHE: &str = "private, max-age=31536000, immutable";
const UNTAGGED_CACHE: &str = "private, max-age=300";
const ORIGINAL_CACHE: &str = "private, max-age=86400";
const REMOTE_CACHE: &str = "private, max-age=604800, immutable";

pub(super) async fn poster(web: &Web, id: ItemId, query: &str) -> Result<Response<Body>, Fault> {
    let width = match param(query, "w") {
        None => DEFAULT_WIDTH,
        Some(text) => text
            .parse()
            .ok()
            .filter(|width| WIDTHS.contains(width))
            .ok_or(Fault::BadRequest("w must be 160, 320 or 640"))?,
    };
    let snap = web.snapshot().await?;
    let live = web.live(&snap).await;
    let catalogue = live
        .outcome
        .as_ref()
        .map_err(|error| Fault::Unavailable(format!("cannot reach Jellyfin: {error}")))?;
    let owned = snap.owned_collections().contains(&CollectionId::new(id));
    if !catalogue.contains(id) && !owned {
        return Err(Fault::NotFound);
    }
    let image = catalogue
        .client
        .resized_image(id, ImageType::Primary, width)
        .await
        .map_err(|error| Fault::Upstream(format!("cannot read the poster: {}", describe(&error))))?
        .ok_or(Fault::NotFound)?;
    if image.bytes.len() > IMAGE_LIMIT {
        return Err(too_large());
    }
    let cache = if param(query, "tag").is_some_and(|tag| !tag.is_empty()) {
        TAGGED_CACHE
    } else {
        UNTAGGED_CACHE
    };
    respond(&image.content_type, image.bytes, cache)
}

pub(super) async fn original(web: &Web, id: ItemId) -> Result<Response<Body>, Fault> {
    let state = web.state.clone();
    let image = tokio::task::spawn_blocking(move || Store::new(&state, false).load_original(id))
        .await
        .map_err(|_| Fault::Unavailable("vetrina is shutting down".into()))?
        .map_err(|error| {
            Fault::State(format!(
                "cannot read the saved original: {}",
                describe(&error)
            ))
        })?
        .ok_or(Fault::NotFound)?;
    respond(&image.content_type, image.bytes, ORIGINAL_CACHE)
}

pub(super) async fn remote(web: &Web, key: &str, query: &str) -> Result<Response<Body>, Fault> {
    if key.len() != 16 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Fault::NotFound);
    }
    let key = u64::from_str_radix(key, 16).map_err(|_| Fault::NotFound)?;
    let snap = web.snapshot().await?;
    let known = snap.remote(key).ok_or(Fault::NotFound)?;
    let url = if param(query, "full") == Some("1") {
        known.url.clone()
    } else {
        known
            .thumbnail
            .clone()
            .or_else(|| small(&known.url))
            .unwrap_or_else(|| known.url.clone())
    };
    let (content_type, bytes) = fetch(&web.remote, &url).await?;
    respond(&content_type, bytes, REMOTE_CACHE)
}

pub(super) fn small(url: &str) -> Option<String> {
    let mut parsed = reqwest::Url::parse(url).ok()?;
    let path = match parsed.host_str()? {
        "image.tmdb.org" => format!(
            "/t/p/w500/{}",
            parsed.path().strip_prefix("/t/p/original/")?
        ),
        "assets.fanart.tv" => format!("/bigpreview/{}", parsed.path().strip_prefix("/fanart/")?),
        _ => return None,
    };
    parsed.set_path(&path);
    Some(parsed.into())
}

async fn fetch(client: &reqwest::Client, url: &str) -> Result<(String, Bytes), Fault> {
    let url = reqwest::Url::parse(url)
        .ok()
        .filter(|url| url.scheme() == "https")
        .ok_or_else(|| Fault::Upstream("vetrina fetches posters only over https".into()))?;
    let failed = |error: reqwest::Error| {
        Fault::Upstream(format!(
            "cannot fetch the poster: {}",
            describe(&error.without_url())
        ))
    };
    let mut response = client.get(url).send().await.map_err(failed)?;
    let status = response.status();
    if !status.is_success() {
        return Err(Fault::Upstream(format!(
            "the poster's host answered {status}"
        )));
    }
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(image_type)
        .ok_or_else(|| Fault::Upstream("the poster's host did not answer with an image".into()))?;
    if response
        .content_length()
        .is_some_and(|length| usize::try_from(length).map_or(true, |length| length > IMAGE_LIMIT))
    {
        return Err(too_large());
    }
    let mut body = BytesMut::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        if body.len() + chunk.len() > IMAGE_LIMIT {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok((content_type.to_owned(), body.freeze()))
}

fn too_large() -> Fault {
    Fault::Upstream(format!(
        "the poster is larger than {} MiB",
        IMAGE_LIMIT >> 20
    ))
}

fn image_type(content_type: &str) -> Option<&'static str> {
    let essence = content_type.split(';').next()?.trim();
    IMAGE_TYPES
        .iter()
        .find(|known| known.eq_ignore_ascii_case(essence))
        .copied()
}

fn respond(content_type: &str, bytes: Bytes, cache: &'static str) -> Result<Response<Body>, Fault> {
    let content_type = image_type(content_type).ok_or_else(|| {
        Fault::Upstream(format!(
            "{content_type} is not an image the dashboard shows"
        ))
    })?;
    let mut response = Response::new(Full::new(bytes));
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache));
    Ok(response)
}
