use std::time::Duration;

use bytes::{Bytes, BytesMut};
use reqwest::header::CONTENT_TYPE;

use crate::http::tls_config;
use crate::report::describe;

const TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IMAGE_TYPES: [&str; 5] = [
    "image/jpeg",
    "image/png",
    "image/webp",
    "image/gif",
    "image/avif",
];

#[derive(Debug, thiserror::Error)]
pub(crate) enum RemoteError {
    #[error("vetrina fetches posters only over https")]
    NotHttps,
    #[error("cannot fetch the poster: {0}")]
    Failed(String),
    #[error("the poster's host answered {0}")]
    Status(reqwest::StatusCode),
    #[error("the poster's host did not answer with an image")]
    NotImage,
    #[error("the poster is larger than {} MiB", .0 >> 20)]
    TooLarge(usize),
}

pub(crate) fn client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .tls_backend_preconfigured(tls_config()?)
        .user_agent(format!("vetrina/{}", crate::VERSION))
        .timeout(TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(4)
        .build()?)
}

pub(crate) fn small(url: &str) -> Option<String> {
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

pub(crate) async fn fetch(
    client: &reqwest::Client,
    url: &str,
    limit: usize,
) -> Result<(&'static str, Bytes), RemoteError> {
    let url = reqwest::Url::parse(url)
        .ok()
        .filter(|url| url.scheme() == "https")
        .ok_or(RemoteError::NotHttps)?;
    let failed = |error: reqwest::Error| RemoteError::Failed(describe(&error.without_url()));
    let mut response = client.get(url).send().await.map_err(failed)?;
    let status = response.status();
    if !status.is_success() {
        return Err(RemoteError::Status(status));
    }
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(image_type)
        .ok_or(RemoteError::NotImage)?;
    if response
        .content_length()
        .is_some_and(|length| usize::try_from(length).map_or(true, |length| length > limit))
    {
        return Err(RemoteError::TooLarge(limit));
    }
    let mut body = BytesMut::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        if body.len() + chunk.len() > limit {
            return Err(RemoteError::TooLarge(limit));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((content_type, body.freeze()))
}

pub(crate) fn image_type(content_type: &str) -> Option<&'static str> {
    let essence = content_type.split(';').next()?.trim();
    IMAGE_TYPES
        .iter()
        .find(|known| known.eq_ignore_ascii_case(essence))
        .copied()
}
